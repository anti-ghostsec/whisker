//! Room info, members, creating rooms and a room's files.

use crate::*;

impl Ctl {
    /// Shows the room info panel: description, pinned messages, settings, members.
    pub(crate) async fn open_room_info(&self) {
        let Some((key, room)) = self.current_room().await else { return };
        let d = whisker_core::rooms::details(&room).await;
        // A space: your rooms, those it lists first, to add or take out.
        let mut space_rooms: Vec<(String, String, bool)> = Vec::new();
        if timeline::is_space(&room) {
            let inside: std::collections::HashSet<OwnedRoomId> = timeline::read_space_children(&room).await.into_iter().collect();
            for r in room.client().joined_rooms() {
                if r.room_id() == room.room_id() || timeline::is_space(&r) {
                    continue;
                }
                space_rooms.push((r.room_id().to_string(), timeline::room_name(&r).await, inside.contains(r.room_id())));
            }
            space_rooms.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        }
        self.ui(move |u| {
            let items: Vec<SpacePickItem> = space_rooms.iter().map(|(id, name, inside)| SpacePickItem { id: s(id), name: s(name), inside: *inside }).collect();
            u.set_space_picks(ModelRc::new(VecModel::from(items)));
        });
        self.fetch_avatars(key.0, d.avatar.clone());
        let px = self.avatars.clone();
        let (id, pinned) = (key.1.to_string(), d.pinned.clone());
        // Who this device leaves out of the padlock's secrets here, and why
        // (it may ask servers, so it comes after the rest).
        self.ui(|u| {
            u.set_pq_left_out(s(""));
            u.set_pq_identity_changes(ModelRc::new(VecModel::from(Vec::<IdentityChange>::new())));
        });
        if d.pq || whisker_core::secure::lock_on(&room) {
            let me = self.clone();
            let r = room.clone();
            self.spawn(async move {
                // Changed identities first: they come from what's kept here.
                if let Ok(list) = whisker_core::secure::identity_changes(&r).await {
                    let rows: Vec<IdentityChange> = list
                        .into_iter()
                        .map(|(user, was, now, identity)| IdentityChange { user: s(user), was: s(was), now: s(now), identity: s(identity) })
                        .collect();
                    me.ui(move |u| u.set_pq_identity_changes(ModelRc::new(VecModel::from(rows))));
                }
                let text = match whisker_core::secure::left_out(&r).await {
                    Ok(list) => list.iter().map(|(user, device, why)| format!("• {user}, {device}: {why}")).collect::<Vec<_>>().join("\n"),
                    Err(e) => format!("Couldn't check who can read them: {e:#}"),
                };
                me.ui(move |u| u.set_pq_left_out(s(text)));
            });
        }
        self.ui(move |u| {
            let (initial, hue) = initial_hue(&d.name);
            let avatar = ui::with(|m| m.avatar(&d.avatar, &px)).unwrap_or_default();
            u.set_room_details(RoomDetails {
                id: s(&id),
                name: s(&d.name),
                topic: s(&d.topic),
                alias: s(&d.alias),
                initial,
                hue,
                avatar,
                encrypted: d.encrypted,
                join_rule: s(&d.join_rule),
                join_kind: s(&d.join_kind),
                can_set_join: d.can_set_join,
                history: s(&d.history),
                secure: s(&d.secure),
                members: s(format!("{} members", d.members)),
                can_edit: d.can_edit,
                can_set_avatar: d.can_set_avatar,
                can_invite: d.can_invite,
                can_move_pq: d.can_move_pq,
                pq: d.pq,
            });
            u.set_current_pins(pinned.len() as i32);
            let pins: Vec<PinnedItem> = pinned.iter().map(|(w, t, id)| PinnedItem { who: s(w), text: s(t), id: s(id) }).collect();
            u.set_pinned(ModelRc::new(VecModel::from(pins)));
            u.set_members(ModelRc::default());
            u.set_media_sections(ModelRc::default());
            u.set_file_sections(ModelRc::default());
            u.set_link_sections(ModelRc::default());
            u.set_files_shown(false);
            u.set_files_loading(false);
            u.set_members_loading(true);
            u.set_room_info_status(s(""));
            u.set_info_editing(false);
            u.set_profile_open(false);
            u.set_room_info_open(true);
            u.set_pane(2);
        });
        // What this device knows first (instant), then the full list.
        if let Ok(list) = whisker_core::rooms::members_cached(&room).await
            && !list.is_empty()
        {
            self.show_members(key.0, list, true);
        }
        match whisker_core::rooms::members(&room).await {
            Ok(list) => self.show_members(key.0, list, false),
            Err(e) => {
                let m = format!("Couldn't load members: {e}");
                self.ui(move |u| {
                    u.set_members_loading(false);
                    u.set_room_info_status(s(m));
                });
            }
        }
    }

    /// Fills the room info's member list (`loading`: more may come).
    pub(crate) fn show_members(&self, account: AccountId, list: Vec<whisker_core::rooms::Member>, loading: bool) {
        self.fetch_avatars(account, list.iter().take(200).filter_map(|m| m.avatar.clone()));
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<MemberItem> = ui::with(|m| {
                list.iter()
                    .map(|mem| {
                        let (initial, hue) = initial_hue(&mem.name);
                        MemberItem {
                            user_id: s(mem.user_id.as_str()),
                            name: s(&mem.name),
                            initial,
                            hue,
                            avatar: m.avatar(&mem.avatar, &px),
                            role: s(whisker_core::rooms::role_name(mem.level)),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_members(ModelRc::new(VecModel::from(items)));
            u.set_members_loading(loading);
        });
    }

    pub(crate) async fn room_invite(&self, users: String) {
        let Some((_, room)) = self.current_room().await else { return };
        // Said at once: one to another server waits for that server, and
        // nothing showed meanwhile, as if the button did nothing.
        let asked = users.split([',', ' ', '\n']).filter(|u| !u.trim().is_empty()).count();
        self.ui(move |u| u.set_room_info_status(s(if asked == 1 { "Inviting…".to_owned() } else { format!("Inviting {asked} people…") })));
        let m = match whisker_core::rooms::invite(&room, &users).await {
            Ok(results) => {
                let done: Vec<String> = results.iter().filter(|(_, r)| r.is_ok()).map(|(u, _)| u.to_string()).collect();
                let failed: Vec<String> = results.iter().filter_map(|(u, r)| r.as_ref().err().map(|e| format!("couldn't invite {u}: {e:#}"))).collect();
                let mut lines = Vec::new();
                if !done.is_empty() {
                    lines.push(format!("Invited {}.", done.join(", ")));
                }
                lines.extend(failed);
                lines.join("\n")
            }
            Err(e) => format!("{e:#}"),
        };
        self.ui(move |u| u.set_room_info_status(s(m)));
    }

    /// "change" picks a picture for the open room's icon; "remove" clears it.
    pub(crate) async fn room_avatar(&self, action: String) {
        let Some((_, room)) = self.current_room().await else { return };
        let r = match action.as_str() {
            "remove" => whisker_core::rooms::set_room_avatar(&room, None).await,
            "change" => {
                let Some(path) = pick_paths("Choose a room picture", IMAGE_EXTS, false).await.into_iter().next() else { return };
                self.ui(|u| u.set_room_info_status(s("Uploading picture…")));
                whisker_core::rooms::set_room_avatar(&room, Some(&path)).await
            }
            _ => return,
        };
        match r {
            Ok(()) => {
                self.open_room_info().await;
                self.ui(|u| u.set_room_info_status(s("Picture updated.")));
                self.schedule_rooms();
            }
            Err(e) => {
                let m = format!("Couldn't change the picture: {e:#}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    pub(crate) async fn set_join_rule(&self, rule: String) {
        let Some((key, room)) = self.current_room().await else { return };
        let Some(client) = self.mgr.client(key.0).await else { return };
        match whisker_core::rooms::set_join_rule(&client, &room, &rule).await {
            Ok(()) => {
                self.ui(|u| u.set_room_info_status(s("Saved.")));
                // The server's answer comes with the next sync.
                tokio::time::sleep(Duration::from_millis(800)).await;
                self.open_room_info().await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    pub(crate) async fn room_edit(&self, name: String, topic: String) {
        let Some((_, room)) = self.current_room().await else { return };
        match whisker_core::rooms::edit(&room, &name, &topic).await {
            Ok(()) => {
                self.ui(|u| u.set_room_info_status(s("Saved.")));
                self.open_room_info().await;
                self.schedule_rooms();
            }
            Err(e) => {
                let m = format!("Couldn't save: {e}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_room(&self, name: String, topic: String, public: bool, alias: String, encrypted: bool, invite: String, hidden: bool, pq: bool, space: bool) {
        // A space is never encrypted (the options are hidden for one).
        let encrypted = encrypted && !space;
        // Only for a private, encrypted room (the options are hidden otherwise).
        let secure = if encrypted && !public { whisker_core::secure::Kind { pq, hidden_state: hidden } } else { Default::default() };
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let invite = match whisker_core::rooms::parse_users(&invite) {
            Ok(i) => i,
            Err(e) => {
                let m = format!("{e:#}");
                return self.ui(move |u| u.set_create_error(s(m)));
            }
        };
        self.ui(|u| {
            u.set_busy(true);
            u.set_create_error(s(""));
        });
        let res = whisker_core::rooms::create_room(&client, whisker_core::rooms::NewRoom { name, topic, public, alias, encrypted, invite, secure, direct: false, space }).await;
        self.ui(|u| u.set_busy(false));
        match res {
            Ok(room) => {
                // Some servers encrypt every new room whatever was asked:
                // said, so nobody thinks it's readable without keys.
                if !encrypted && room.latest_encryption_state().await.is_ok_and(|s| s.is_encrypted()) {
                    self.status("Your server encrypted this room anyway (it's set to encrypt every new room). Encryption can't be turned off once it's on.");
                }
                self.ui(|u| {
                    u.set_create_open(false);
                    u.set_exploring(false);
                    u.set_pane(2);
                    u.set_stick_bottom(true);
                });
                self.select_room(room.room_id().to_string()).await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| u.set_create_error(s(m)));
            }
        }
    }

    /// "Direct message" in Create a room: a chat with someone known only by
    /// their address. An ordinary one already open with them is opened
    /// instead; one with the post-quantum lock is always new.
    pub(crate) async fn start_dm(&self, user: String, encrypted: bool, pq: bool) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let fail = |c: &Self, m: String| c.ui(move |u| u.set_create_error(s(m)));
        let user = user.trim().to_owned();
        let user = if user.starts_with('@') || user.is_empty() { user } else { format!("@{user}") };
        let Ok(user) = OwnedUserId::try_from(user.as_str()) else {
            return fail(self, format!("“{user}” isn't an address like @name:server"));
        };
        if client.user_id() == Some(user.as_ref()) {
            return fail(self, "That's your own address.".to_owned());
        }
        let pq = pq && encrypted;
        let existing = if pq { None } else { client.get_dm_room(&user).filter(|r| r.state() != matrix_sdk::RoomState::Left) };
        // Only a chat encrypted the way that was asked for: an encrypted DM
        // must never quietly open an old unencrypted chat.
        let existing = match existing {
            Some(r) if r.latest_encryption_state().await.map(|e| e.is_encrypted()).unwrap_or(false) == encrypted => Some(r),
            _ => None,
        };
        let room = match existing {
            Some(r) => Ok(r),
            None => {
                self.ui(|u| {
                    u.set_busy(true);
                    u.set_create_error(s(""));
                });
                // Somebody who doesn't exist can't be invited: said before a room is made.
                if let Err(e) = client.account().fetch_user_profile_of(&user).await {
                    if e.as_client_api_error().is_some_and(|c| c.status_code.as_u16() == 404) {
                        self.ui(|u| u.set_busy(false));
                        return fail(self, format!("{user} doesn't seem to exist. Check the address."));
                    }
                }
                let secure = whisker_core::secure::Kind { pq, hidden_state: false };
                let new = whisker_core::rooms::NewRoom {
                    name: String::new(),
                    topic: String::new(),
                    public: false,
                    alias: String::new(),
                    encrypted,
                    invite: vec![user.clone()],
                    secure,
                    direct: true,
                    space: false,
                };
                let r = whisker_core::rooms::create_room(&client, new).await;
                self.ui(|u| u.set_busy(false));
                r
            }
        };
        match room {
            Ok(room) => {
                self.ui(|u| {
                    u.set_create_open(false);
                    u.set_exploring(false);
                    u.set_pane(2);
                    u.set_stick_bottom(true);
                });
                self.select_room(room.room_id().to_string()).await;
            }
            Err(e) => fail(self, format!("{e:#}")),
        }
    }

    /// The room panel's file list: "load" starts it (with the files already
    /// loaded in the chat), "more" looks further back through the room's
    /// history, "older-T" and "newer-T" turn tab T's page (an older page that
    /// isn't loaded yet is looked for first).
    pub(crate) async fn room_files(&self, what: String) {
        let Some((key, room)) = self.current_room().await else { return };
        // The filter above the list: back to each tab's first page.
        if let Some(q) = what.strip_prefix("filter:") {
            let filter = {
                let mut st = self.st.lock().unwrap();
                let Some(f) = st.files.as_mut().filter(|f| f.key == key) else { return };
                f.words = find::words(q);
                f.page = [0; FILE_TABS];
                f.filter_gen += 1;
                if f.words.is_empty() {
                    None
                } else {
                    Some(f.filter_gen)
                }
            };
            self.show_files(false);
            // The filter covers the whole room, not only the files found
            // so far: it looks further back until the start (or
            // FILES_FILTER_PAGES pages), stopping when the filter changes.
            let Some(filter) = filter else { return };
            let mut asked = 0;
            loop {
                let go_on = {
                    let st = self.st.lock().unwrap();
                    st.files.as_ref().filter(|f| f.key == key).is_some_and(|f| f.filter_gen == filter && (!f.asked || f.token.is_some()))
                };
                if !go_on || asked >= FILES_FILTER_PAGES || self.current().as_ref() != Some(&key) {
                    break;
                }
                self.look_for_files(&key, &room, None, FILES_PAGES_PER_LOOK).await;
                asked += FILES_PAGES_PER_LOOK;
                if self.st.lock().unwrap().files_failed.is_some() {
                    break;
                }
                let same = self.st.lock().unwrap().files.as_ref().is_some_and(|f| f.filter_gen == filter);
                if same {
                    self.show_files_after_look();
                }
            }
            return;
        }
        if let Some((dir, tab)) = what.split_once('-').and_then(|(d, t)| Some((d.to_owned(), t.parse::<usize>().ok().filter(|t| *t < FILE_TABS)?))) {
            let need_more = {
                let mut st = self.st.lock().unwrap();
                let Some(f) = st.files.as_mut().filter(|f| f.key == key) else { return };
                let count = f.items.iter().filter(|m| f.lists(m, tab)).count();
                match dir.as_str() {
                    "newer" => {
                        f.page[tab] = f.page[tab].saturating_sub(1);
                        false
                    }
                    "older" if (f.page[tab] + 1) * FILES_PAGE[tab] < count => {
                        f.page[tab] += 1;
                        false
                    }
                    "older" => !f.asked || f.token.is_some(),
                    _ => return,
                }
            };
            if !need_more {
                return self.show_files(false);
            }
            // The next page isn't loaded: look further back for this tab's
            // kind of file (a look that only turned up the other kind left
            // it on the same page), then go to it if anything turned up.
            let want = {
                let st = self.st.lock().unwrap();
                let Some(f) = st.files.as_ref().filter(|f| f.key == key) else { return };
                (tab, (f.page[tab] + 2) * FILES_PAGE[tab])
            };
            self.look_for_files(&key, &room, Some(want), FILES_PAGES_PER_TURN).await;
            let (turned, more) = {
                let mut st = self.st.lock().unwrap();
                let Some(f) = st.files.as_mut().filter(|f| f.key == key) else { return };
                let count = f.items.iter().filter(|m| f.lists(m, tab)).count();
                let turned = (f.page[tab] + 1) * FILES_PAGE[tab] < count;
                if turned {
                    f.page[tab] += 1;
                }
                (turned, !f.asked || f.token.is_some())
            };
            let failed = self.st.lock().unwrap().files_failed.is_some();
            self.show_files_after_look();
            if !turned && more && !failed {
                let note = match tab {
                    0 => "No older pictures or videos turned up in that stretch of the room's history: Older looks further back.",
                    1 => "No older files turned up in that stretch of the room's history: Older looks further back.",
                    _ => "No older links turned up in that stretch of the room's history: Older looks further back.",
                };
                self.ui(move |u| u.set_files_note(s(note)));
            }
            return;
        }
        {
            let mut st = self.st.lock().unwrap();
            let fresh = what == "load" || st.files.as_ref().is_none_or(|f| f.key != key);
            if fresh {
                let items: Vec<HistoryItem> = st.messages.get(&key).map(|l| l.iter().filter(|m| is_listed_file(m)).cloned().collect()).unwrap_or_default();
                st.files = Some(RoomFiles { key: key.clone(), words: Vec::new(), filter_gen: 0, items, thumbs: HashMap::new(), token: None, asked: false, page: [0; FILE_TABS], on_page: HashSet::new(), walked: Vec::new() });
            }
        }
        // Enough for a first page of Media, the tab that opens first.
        self.look_for_files(&key, &room, Some((0, FILES_PAGE[0])), FILES_PAGES_PER_LOOK).await;
        self.show_files_after_look();
    }

    /// One look further back through the room's history for files (at most
    /// [`FILES_PAGES_PER_LOOK`] requests): until `want` (a tab, and how many
    /// of its kind of file) is met, or [`FILES_PER_LOOK`] new ones of any
    /// kind without it.
    pub(crate) async fn look_for_files(&self, key: &RoomKey, room: &matrix_sdk::Room, want: Option<(usize, usize)>, most: usize) {
        let (mut token, mut asked) = {
            let st = self.st.lock().unwrap();
            let Some(f) = st.files.as_ref().filter(|f| &f.key == key) else { return };
            (f.token.clone(), f.asked)
        };
        self.show_files(true);
        let mut found = 0;
        for _ in 0..most {
            if asked && token.is_none() {
                break;
            }
            match timeline::history_within(room, token.clone(), PAGE, 1).await {
                Ok(page) => {
                    let next = page.older.clone().filter(|t| Some(t) != token.as_ref());
                    let mut st = self.st.lock().unwrap();
                    let Some(f) = st.files.as_mut().filter(|f| &f.key == key) else { return };
                    if f.walked.len() < WALKED_PAGES {
                        f.walked.push(timeline::Page { older: next.clone(), ..page.clone() });
                    }
                    for m in page.items.into_iter().filter(is_listed_file) {
                        if !f.items.iter().any(|x| x.event_id == m.event_id) {
                            f.items.push(m);
                            found += 1;
                        }
                    }
                    (f.token, f.asked) = (next.clone(), true);
                    (token, asked) = (next, true);
                }
                Err(e) => {
                    tracing::info!("couldn't look for files in {}: {e:#}", key.1);
                    self.st.lock().unwrap().files_failed = Some(e.to_string());
                    break;
                }
            }
            let met = match want {
                Some((tab, n)) => self.st.lock().unwrap().files.as_ref().is_some_and(|f| f.items.iter().filter(|m| f.lists(m, tab)).count() >= n),
                None => found >= FILES_PER_LOOK,
            };
            if met || self.current().as_ref() != Some(key) {
                break;
            }
        }
    }

    pub(crate) fn show_files_after_look(&self) {
        let failed = self.st.lock().unwrap().files_failed.take();
        if let Some(e) = failed {
            let note = format!("Couldn't look further back right now ({e}). A server in this room may be down; try again later.");
            self.ui(move |u| u.set_files_note(s(note)));
            self.show_files_list(false);
        } else {
            self.show_files(false);
        }
    }

    pub(crate) fn show_files(&self, loading: bool) {
        let (more, empty, filtered, none_match) = {
            let st = self.st.lock().unwrap();
            let Some(f) = st.files.as_ref() else { return };
            let none_match = !f.words.is_empty() && !f.items.iter().any(|m| file_listed(m) && find::hit(&f.words, m));
            (!f.asked || f.token.is_some(), f.items.is_empty(), !f.words.is_empty(), none_match)
        };
        let note = match (empty, more) {
            _ if none_match && more => "Nothing matches in the files found so far. Older › looks further back.",
            _ if none_match => "Nothing matches.",
            (true, false) => "No files have been sent in this room.",
            (true, true) => "No files found yet.",
            (false, false) if !filtered => "That's every file in the room.",
            _ => "",
        };
        self.ui(move |u| u.set_files_note(s(note)));
        self.show_files_list(loading);
    }

    /// Shows the page each tab is on. Only those pages' previews are kept:
    /// turning the page lets go of the last one's (fetched again on the way
    /// back), so a long list never piles up in memory.
    pub(crate) fn show_files_list(&self, loading: bool) {
        #[allow(clippy::type_complexity)]
        let (rows, pages) = {
            let mut guard = self.st.lock().unwrap();
            let st = &mut *guard;
            let cards = &st.link_cards;
            let Some(f) = st.files.as_mut() else { return };
            let more = !f.asked || f.token.is_some();
            let mut items: Vec<&HistoryItem> = f.items.iter().filter(|m| file_listed(m) && find::hit(&f.words, m)).collect();
            items.sort_by_key(|m| std::cmp::Reverse(m.ts));
            let mut shown: Vec<&HistoryItem> = Vec::new();
            let mut pages = [(0usize, false, false); FILE_TABS];
            for tab in 0..FILE_TABS {
                let all: Vec<&HistoryItem> = items.iter().copied().filter(|m| file_tab(m) == tab).collect();
                let size = FILES_PAGE[tab];
                let last = all.len().saturating_sub(1) / size;
                let page = f.page[tab].min(last);
                f.page[tab] = page;
                let loaded_older = (page + 1) * size < all.len();
                pages[tab] = (page, loaded_older, loaded_older || more);
                shown.extend(all.into_iter().skip(page * size).take(size));
            }
            let on_page: HashSet<OwnedEventId> = shown.iter().map(|m| m.event_id.clone()).collect();
            #[allow(clippy::type_complexity)]
            let rows: Vec<(String, String, String, &'static str, bool, Option<ui::Pixels>, String, String)> = shown
                .iter()
                .filter_map(|m| {
                    let month = local(m.ts).map(|t| t.format("%B %Y").to_string()).unwrap_or_default();
                    let Some(media) = m.media.as_ref().filter(|x| !x.linked) else {
                        // A message with links: its first, titled by its
                        // preview when that's been loaded (a video's name).
                        let links = format::links(&m.body);
                        let url = links.first()?.clone();
                        let card = cards.get(&m.event_id).filter(|c| c.state == ui::CardState::Ready);
                        let title = card.map(|c| c.title.trim().to_owned()).filter(|t| !t.is_empty());
                        let mut detail = Vec::new();
                        if title.is_some() {
                            detail.push(url.clone());
                        }
                        detail.extend([m.sender_label().to_owned(), seen_label(m.ts)]);
                        if links.len() > 1 {
                            detail.push(format!("+{} more", links.len() - 1));
                        }
                        let thumb = card.and_then(|c| c.picture.clone());
                        return Some((m.event_id.to_string(), title.unwrap_or_else(|| url.clone()), detail.join(" · "), "LINK", false, thumb, month, url));
                    };
                    let (kind, image) = match media.kind {
                        MediaKind::Image => ("IMG", true),
                        MediaKind::Video => ("VIDEO", false),
                        MediaKind::Audio => ("AUDIO", false),
                        MediaKind::File => ("FILE", false),
                    };
                    let mut detail = vec![m.sender_label().to_owned(), seen_label(m.ts)];
                    if let Some(n) = media.size {
                        detail.push(ui::human_size(n));
                    }
                    let thumb = f.thumbs.get(&m.event_id).cloned().flatten();
                    Some((m.event_id.to_string(), timeline::plain_name(&media.name), detail.join(" · "), kind, image, thumb, month, String::new()))
                })
                .collect();
            f.thumbs.retain(|id, _| on_page.contains(id));
            f.on_page = on_page;
            (rows, pages)
        };
        self.ui(move |u| {
            // Media (pictures and videos), the other files, and links, each by month.
            let (mut media, mut other, mut links): (Vec<FileSection>, Vec<FileSection>, Vec<FileSection>) = Default::default();
            let mut sections: [Vec<(String, Vec<FileItem>)>; FILE_TABS] = Default::default();
            for (id, name, detail, kind, image, thumb, month, url) in rows {
                let item = FileItem { id: s(id), name: s(name), detail: s(detail), kind: s(kind), image, thumb: thumb.map(Image::from_rgba8).unwrap_or_default(), url: s(url) };
                let list = &mut sections[match kind {
                    "IMG" | "VIDEO" => 0,
                    "LINK" => 2,
                    _ => 1,
                }];
                match list.last_mut() {
                    Some((m, items)) if *m == month => items.push(item),
                    _ => list.push((month, vec![item])),
                }
            }
            let [m, o, l] = sections;
            for (into, from) in [(&mut media, m), (&mut other, o), (&mut links, l)] {
                into.extend(from.into_iter().map(|(title, items)| FileSection { title: s(title), items: ModelRc::new(VecModel::from(items)) }));
            }
            u.set_media_sections(ModelRc::new(VecModel::from(media)));
            u.set_file_sections(ModelRc::new(VecModel::from(other)));
            u.set_link_sections(ModelRc::new(VecModel::from(links)));
            let pages: Vec<FilesPage> = pages.iter().map(|&(p, loaded, older)| FilesPage { page: p as i32 + 1, older, older_loaded: loaded }).collect();
            u.set_files_pages(ModelRc::new(VecModel::from(pages)));
            u.set_files_loading(loading);
            u.set_files_shown(true);
        });
        self.fetch_file_thumbs();
    }

    /// Fetches small previews of the pictures and videos on the pages shown
    /// (newest first), each put in its tile as it comes. A picture already
    /// shown in the chat is used as it is.
    pub(crate) fn fetch_file_thumbs(&self) {
        let (key, wanted) = {
            let mut st = self.st.lock().unwrap();
            let st = &mut *st;
            let Some(f) = st.files.as_mut() else { return };
            let mut items: Vec<&HistoryItem> = f
                .items
                .iter()
                .filter(|m| f.on_page.contains(&m.event_id) && !f.thumbs.contains_key(&m.event_id) && !m.media.as_ref().is_some_and(|x| filters::hides(&m.sender, x)))
                .collect();
            items.sort_by_key(|m| std::cmp::Reverse(m.ts));
            let mut wanted = Vec::new();
            let mut have = Vec::new();
            for m in items {
                let Some(media) = m.media.as_ref() else { continue };
                if let Some(Some(px)) = st.pictures.get(&m.event_id) {
                    have.push((m.event_id.clone(), px.clone()));
                    continue;
                }
                // Small previews: the sender's own, one the server makes of
                // a plain picture, or a small encrypted picture itself (most
                // apps send no preview of one: it'd be as big). Never a big
                // file whole just to list it.
                let plain = matches!(media.source, MediaSource::Plain(_));
                let source = match media.kind {
                    MediaKind::Image | MediaKind::Video if media.thumbnail.is_some() => media.thumbnail.clone().map(|t| (t, None)),
                    MediaKind::Image if plain && media.size.is_none_or(|n| n <= MAX_SERVER_THUMBNAILED) => Some((media.source.clone(), Some(FILE_THUMB_PX))),
                    MediaKind::Image if media.size.is_some_and(|n| n <= MAX_LISTED_PICTURE_BYTES) => Some((media.source.clone(), None)),
                    _ => None,
                };
                match source {
                    Some(src) => wanted.push((m.event_id.clone(), src)),
                    None => {
                        f.thumbs.insert(m.event_id.clone(), None);
                    }
                }
            }
            for (id, px) in have {
                f.thumbs.insert(id, Some(px));
            }
            // Being fetched: not asked for twice.
            for (id, _) in &wanted {
                f.thumbs.insert(id.clone(), None);
            }
            (f.key.clone(), wanted)
        };
        if wanted.is_empty() {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(key.0).await else { return };
            for (id, (src, thumb)) in wanted {
                let (c, client, key) = (c.clone(), client.clone(), key.clone());
                tokio::spawn(async move {
                    let _slot = FILE_LIST_SLOTS.acquire().await;
                    // The list was closed, is another room's now, or was
                    // turned to another page.
                    if !c.st.lock().unwrap().files.as_ref().is_some_and(|f| f.key == key && f.on_page.contains(&id)) {
                        return;
                    }
                    // A few tries, each waiting longer: on a phone a page of
                    // previews asked for at once often has some fail, and
                    // they stayed blank until the page was looked at again.
                    let mut px = None;
                    for wait in [0u64, 2, 6] {
                        if wait > 0 {
                            tokio::time::sleep(Duration::from_secs(wait)).await;
                            if !c.st.lock().unwrap().files.as_ref().is_some_and(|f| f.key == key && f.on_page.contains(&id)) {
                                return;
                            }
                        }
                        let fetch = timeline::download_in(&client, &key.1, &src, thumb);
                        let got = if wait > 0 {
                            tokio::time::timeout(PATIENT_PREVIEW, whisker_core::media_fetch::with_progress(Default::default(), fetch))
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("the server took too long to answer")))
                        } else {
                            fetch.await
                        };
                        match got {
                            Ok(b) => {
                                px = tokio::task::spawn_blocking(move || decode(&b, 360, 360, true)).await.ok().flatten();
                                break;
                            }
                            Err(e) => tracing::debug!("couldn't fetch a file preview: {e:#}"),
                        }
                    }
                    let Some(px) = px else { return };
                    {
                        let mut st = c.st.lock().unwrap();
                        let Some(f) = st.files.as_mut().filter(|f| f.key == key && f.on_page.contains(&id)) else { return };
                        f.thumbs.insert(id.clone(), Some(px.clone()));
                    }
                    let id = id.to_string();
                    c.ui(move |u| {
                        // Into its tile, in whichever month it's under.
                        for sections in [u.get_media_sections(), u.get_file_sections(), u.get_link_sections()] {
                            for sec in sections.iter() {
                                if let Some(i) = (0..sec.items.row_count()).find(|&i| sec.items.row_data(i).is_some_and(|f| f.id == id))
                                    && let Some(mut row) = sec.items.row_data(i)
                                {
                                    row.thumb = Image::from_rgba8(px);
                                    sec.items.set_row_data(i, row);
                                    return;
                                }
                            }
                        }
                    });
                });
            }
        });
    }

    /// Opens a web link in the browser, unless the open account uses a
    /// proxy: the browser doesn't, so the site would see your real address
    /// (for an account kept behind Tor, the one thing it's hiding). Then
    /// the link is copied instead, to paste into Tor Browser or the like.
    pub(crate) async fn open_web_link(&self, url: String) {
        let account = self.st.lock().unwrap().account;
        let proxied = match account {
            Some(a) => self.mgr.details(a).await.and_then(|d| d.1).is_some(),
            None => false,
        };
        if proxied {
            self.ui(move |u| u.invoke_copy_text(s(url)));
            self.status("Link copied, not opened: this account uses a proxy and your browser doesn't, so the site would see your real address. Paste it into a browser that uses the same proxy (Tor Browser for Tor).");
        } else {
            open_link(&url);
        }
    }
}
