//! Account and room menus, exploring public rooms and previews.

use crate::*;

impl Ctl {
    pub(crate) async fn account_menu(&self, action: String, id: String) {
        let Ok(aid) = id.parse::<AccountId>() else { return };
        match action.as_str() {
            // "move:N" comes from dragging an account N places.
            a if a == "up" || a == "down" || a.starts_with("move:") => {
                let delta = match a {
                    "up" => -1,
                    "down" => 1,
                    _ => a[5..].parse().unwrap_or(0),
                };
                if let Err(e) = self.mgr.move_account(aid, delta).await {
                    self.status(format!("{e:#}"));
                }
            }
            "settings" => self.open_settings(format!("account:{id}")).await,
            "ai" => self.open_settings(format!("ai:{id}")).await,
            _ => {}
        }
    }

    /// A room or space dropped `dy` pixels from where it was in the list.
    pub(crate) async fn move_room(&self, id: String, dy: f32) {
        self.move_room_by(id, Some(dy), 0).await;
    }

    /// Moves a room or space next to another of its group (People, Rooms,
    /// spaces, or the rooms of one space) and keeps that order, in the
    /// vault only.
    pub(crate) async fn move_room_by(&self, id: String, offset: Option<f32>, step: i32) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let shapes = self.st.lock().unwrap().room_shapes.clone();
        let Some(from) = shapes.iter().position(|r| r.id == id && !r.header) else { return };
        let Some((to, after)) = move_target(&shapes, from, offset, step) else {
            if offset.is_some_and(|d| d.abs() > 30.0) {
                self.status("Rooms move within their own part of the list (People, Rooms, Spaces, or one space's rooms).");
            }
            return;
        };
        let next_to = shapes[to].id.clone();
        // The whole list as it's sorted now, with the room moved.
        let mut order: Vec<String> = self.mgr.rooms(account).await.into_iter().filter(|r| !r.invite).map(|r| r.room_id.to_string()).collect();
        order.retain(|r| r != &id);
        let Some(at) = order.iter().position(|r| r == &next_to) else { return };
        order.insert(if after { at + 1 } else { at }, id);
        if let Err(e) = self.mgr.set_room_order(account, order).await {
            self.status(format!("Couldn't keep that order: {e:#}"));
        }
        self.refresh_rooms().await;
    }

    pub(crate) async fn room_menu(&self, action: String, id: String) {
        match action.as_str() {
            "move-up" => return self.move_room_by(id, None, -1).await,
            "move-down" => return self.move_room_by(id, None, 1).await,
            "sort-recent" => {
                let account = self.st.lock().unwrap().account;
                if let Some(account) = account {
                    let _ = self.mgr.set_room_order(account, Vec::new()).await;
                }
                return self.refresh_rooms().await;
            }
            _ => {}
        }
        let Ok(room_id) = OwnedRoomId::try_from(id) else { return };
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(room) = self.mgr.client(account).await.and_then(|c| c.get_room(&room_id)) else {
            // A space's room you haven't joined: only its address.
            if action == "copy" {
                let link = format!("https://matrix.to/#/{room_id}");
                self.ui(move |u| u.invoke_copy_text(s(link)));
            }
            return;
        };
        let key = (account, room_id.clone());
        match action.as_str() {
            "toggle" => {
                {
                    let mut st = self.st.lock().unwrap();
                    if !st.closed_spaces.remove(&room_id) {
                        st.closed_spaces.insert(room_id);
                    }
                }
                self.refresh_rooms().await;
            }
            "pin" | "unpin" => match room.set_is_favourite(action == "pin", None).await {
                Ok(()) => self.schedule_rooms(),
                Err(e) => self.status(format!("Couldn't change pin: {e}")),
            },
            "accept" => {
                self.status("Joining…");
                match whisker_core::rooms::accept_invite(&room).await {
                    Ok(()) => {
                        timeline::check_room_type(&room).await;
                        self.status("");
                        self.select_room(room_id.to_string()).await;
                    }
                    Err(e) => self.status(format!("Couldn't join: {e:#}")),
                }
            }
            "read" => self.mark_read(&key).await,
            "info" => {
                if self.current().as_ref() != Some(&key) {
                    self.select_room(room_id.to_string()).await;
                }
                self.open_room_info().await;
            }
            "copy" => {
                let link = match room.canonical_alias() {
                    Some(a) => a.to_string(),
                    None => format!("https://matrix.to/#/{room_id}"),
                };
                self.ui(move |u| u.invoke_copy_text(s(link)));
            }
            "leave" => {
                let name = timeline::room_name(&room).await;
                match room.leave().await {
                    Ok(()) => {
                        {
                            let mut st = self.st.lock().unwrap();
                            if st.room.as_ref() == Some(&room_id) {
                                st.room = None;
                            }
                        }
                        self.status(format!("Left {name}"));
                        self.show_messages().await;
                        self.refresh_rooms().await;
                    }
                    Err(e) => self.status(format!("Couldn't leave: {e}")),
                }
            }
            _ => {}
        }
    }

    pub(crate) async fn explore_search(&self, server: String, query: String) {
        self.st.lock().unwrap().explore = (server.trim().to_owned(), query.trim().to_owned(), None, Vec::new());
        self.explore_page().await;
    }

    pub(crate) async fn explore_more(&self) {
        if self.st.lock().unwrap().explore.2.is_some() {
            self.explore_page().await;
        }
    }

    pub(crate) async fn explore_page(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let (server, query, since, _) = self.st.lock().unwrap().explore.clone();
        self.ui(|u| {
            u.set_explore_busy(true);
            u.set_explore_status(s("Searching…"));
        });
        let res = whisker_core::rooms::public_rooms(&client, &server, &query, since).await;
        let status = match res {
            Ok((rooms, next)) => {
                self.fetch_avatars(account, rooms.iter().filter_map(|r| r.avatar.clone()));
                let mut st = self.st.lock().unwrap();
                st.explore.2 = next;
                st.explore.3.extend(rooms);
                if st.explore.3.is_empty() { "No public rooms found.".to_owned() } else { String::new() }
            }
            Err(e) => format!("Couldn't load the directory: {e:#}"),
        };
        self.ui(move |u| {
            u.set_explore_busy(false);
            u.set_explore_status(s(status));
        });
        self.show_explore().await;
    }

    /// Redraws the public room list (also after avatars arrive).
    pub(crate) async fn show_explore(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let (rooms, more) = {
            let st = self.st.lock().unwrap();
            (st.explore.3.clone(), st.explore.2.is_some())
        };
        let joined: HashSet<OwnedRoomId> = client.joined_rooms().iter().map(|r| r.room_id().to_owned()).collect();
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<PublicItem> = ui::with(|m| {
                rooms
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.name);
                        PublicItem {
                            id: s(r.room_id.as_str()),
                            name: s(&r.name),
                            alias: s(r.alias.clone().unwrap_or_default()),
                            topic: s(first_line(r.topic.as_deref().unwrap_or_default())),
                            members: s(format!("{} members", r.members)),
                            initial,
                            hue,
                            avatar: m.avatar(&r.avatar, &px),
                            joined: joined.contains(&r.room_id),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_public_rooms(ModelRc::new(VecModel::from(items)));
            u.set_explore_has_more(more);
        });
    }

    pub(crate) async fn explore_join(&self, target: String) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let joined_id = OwnedRoomId::try_from(target.trim()).ok().filter(|id| client.get_room(id).is_some_and(|r| r.state() == matrix_sdk::RoomState::Joined));
        let room_id = match joined_id {
            Some(id) => id,
            None => {
                self.ui(|u| {
                    u.set_explore_busy(true);
                    u.set_explore_status(s("Joining…"));
                });
                let r = timeline::join(&client, &target).await;
                self.ui(|u| u.set_explore_busy(false));
                match r {
                    Ok(room) => room.room_id().to_owned(),
                    Err(e) => {
                        let m = format!("Couldn't join: {e:#}");
                        return self.ui(move |u| u.set_explore_status(s(m)));
                    }
                }
            }
        };
        self.ui(|u| {
            u.set_explore_status(s(""));
            u.set_exploring(false);
            u.set_pane(2);
            u.set_stick_bottom(true);
        });
        self.select_room(room_id.to_string()).await;
    }

    /// Shows a room (`!id` or `#alias`) without joining it: its name, topic
    /// and, when its history is open to anyone, its newest messages, with a
    /// Join button where the message box goes. `via`: servers that know it.
    pub(crate) async fn open_preview(&self, target: String, via: Vec<String>) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let joined = |id: &OwnedRoomId| client.get_room(id).is_some_and(|r| r.state() == matrix_sdk::RoomState::Joined);
        let from = {
            let exploring = self.read(|u| u.get_exploring()).await.unwrap_or(false);
            if exploring { PreviewFrom::Explore } else { PreviewFrom::Room(self.st.lock().unwrap().room.clone()) }
        };
        let show_room = |id: OwnedRoomId| {
            self.ui(|u| {
                u.set_exploring(false);
                u.set_pane(2);
                u.set_stick_bottom(true);
            });
            self.select_room(id.to_string())
        };
        if let Ok(id) = OwnedRoomId::try_from(target.trim())
            && joined(&id)
        {
            return show_room(id).await;
        }
        let say = |m: String| {
            self.ui(move |u| {
                u.set_explore_status(s(&m));
                u.set_space_status(s(&m));
            })
        };
        say("Looking at the room…".into());
        let via = via.iter().filter_map(|v| matrix_sdk::ruma::OwnedServerName::try_from(v.as_str()).ok()).collect();
        let p = match whisker_core::rooms::preview(&client, &target, via).await {
            Ok(p) => p,
            Err(e) => return say(format!("Couldn't preview it: {e:#}")),
        };
        say(String::new());
        if joined(&p.room_id) {
            return show_room(p.room_id).await;
        }
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        player::stop(&self.ui);
        self.end_preview();
        let key = (account, p.room_id.clone());
        let info = [
            Some(match p.members {
                1 => "1 member".to_owned(),
                n => format!("{n} members"),
            }),
            p.alias.clone(),
            p.encrypted.then(|| "encrypted".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let note = p.note.clone().unwrap_or_default();
        let (id, name, topic) = (p.room_id.to_string(), p.name.clone(), p.topic.clone().unwrap_or_default());
        {
            let mut st = self.st.lock().unwrap();
            st.room = Some(p.room_id.clone());
            st.reply_to = None;
            release_pending(std::mem::take(&mut st.pending_files));
            st.editing = None;
            st.thread = None;
            st.messages.insert(key.clone(), p.messages.clone());
            st.reactions.insert(key, p.reactions.clone());
            st.preview = Some((p, from));
        }
        self.ui(move |u| {
            u.set_exploring(false);
            u.set_pane(2);
            u.set_current_space(false);
            u.set_current_invite(false);
            u.set_current_preview(true);
            u.set_preview_info(s(info));
            u.set_preview_note(s(note));
            u.set_preview_busy(false);
            u.set_current_room(s(&id));
            u.set_current_room_name(s(name));
            u.set_current_room_topic(s(first_line(&topic)));
            u.set_current_room_topic_full(s(&topic));
            u.set_thread_open(false);
            u.set_loading_history(false);
            u.set_has_older(false);
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_can_moderate(false);
            u.set_can_delete_others(false);
            u.set_stick_bottom(true);
        });
        self.show_messages().await;
    }

    /// Forgets the room being previewed (and its messages), if any.
    pub(crate) fn end_preview(&self) -> Option<(whisker_core::rooms::Preview, PreviewFrom)> {
        let ended = {
            let mut st = self.st.lock().unwrap();
            let ended = st.preview.take();
            if let (Some((p, _)), Some(account)) = (&ended, st.account) {
                let key = (account, p.room_id.clone());
                st.messages.remove(&key);
                st.reactions.remove(&key);
                if st.room.as_ref() == Some(&p.room_id) {
                    st.room = None;
                }
            }
            ended
        };
        if ended.is_some() {
            self.ui(|u| u.set_current_preview(false));
        }
        ended
    }

    /// "Join" on a preview.
    pub(crate) async fn preview_join(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some((p, _)) = self.st.lock().unwrap().preview.clone() else { return };
        self.ui(|u| u.set_preview_busy(true));
        let target: &matrix_sdk::ruma::RoomOrAliasId = (&*p.room_id).into();
        match timeline::join_patiently(&client, target, &p.via).await {
            Ok(room) => {
                timeline::check_room_type(&room).await;
                self.end_preview();
                self.ui(|u| u.set_stick_bottom(true));
                self.select_room(p.room_id.to_string()).await;
            }
            Err(e) => {
                let m = format!("Couldn't join: {e:#}");
                self.ui(move |u| {
                    u.set_preview_busy(false);
                    u.set_preview_note(s(m));
                });
            }
        }
    }

    /// Leaves a preview without joining, back to where it was opened.
    pub(crate) async fn preview_close(&self) {
        let Some((_, from)) = self.end_preview() else { return };
        match from {
            PreviewFrom::Explore => {
                self.ui(|u| {
                    u.set_current_room(s(""));
                    u.set_exploring(true);
                });
                self.show_messages().await;
                self.refresh_rooms().await;
            }
            PreviewFrom::Room(Some(id)) => self.select_room(id.to_string()).await,
            PreviewFrom::Room(None) => {
                self.ui(|u| u.set_current_room(s("")));
                self.show_messages().await;
                self.refresh_rooms().await;
            }
        }
    }

    /// "Preview" on a room listed on the open space's page.
    pub(crate) async fn space_preview(&self, id: String) {
        let Some((key, _)) = self.current_room().await else { return };
        let via = self.st.lock().unwrap().space_rooms.get(&key).and_then(|(_, l)| l.iter().find(|r| r.room_id.as_str() == id).map(|r| r.via.iter().map(|v| v.to_string()).collect()));
        self.open_preview(id, via.unwrap_or_default()).await;
    }

    /// "Preview" on a room in Explore: its directory's server knows it.
    pub(crate) async fn explore_preview(&self, id: String) {
        let server = self.st.lock().unwrap().explore.0.clone();
        let via = whisker_core::rooms::normalize_server(&server).into_iter().collect();
        self.open_preview(id, via).await;
    }
}
