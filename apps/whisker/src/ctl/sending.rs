//! Sending: text, files, polls, stickers and custom emoji.

use crate::*;

impl Ctl {
    /// "Load older messages": loaded ones above what's drawn first, then
    /// the server's.
    pub(crate) async fn load_older(&self) {
        let Some(key) = self.current() else { return };
        if self.st.lock().unwrap().window.get(&key).is_some_and(|w| w.above > 0) {
            return self.window_up().await;
        }
        self.fetch_older().await;
    }

    /// Fetches older messages of the open room from its server (pages that
    /// bring nothing new are stepped over), and draws them.
    pub(crate) async fn fetch_older(&self) {
        let Some((key, room)) = self.current_room().await else { return };
        let Some(Some(mut token)) = self.st.lock().unwrap().older.get(&key).cloned() else { return };
        if self.st.lock().unwrap().older_failed.get(&key).is_some_and(|t| t.elapsed() < OLDER_RETRY) {
            return;
        }
        self.ui(|u| u.set_loading_history(true));
        // Pages holding only what's already here (or only reactions and
        // edits) are stepped over, so scrolling up doesn't stop at them.
        for _ in 0..20 {
            match timeline::history(&room, Some(token.clone()), PAGE).await {
                Ok(page) => {
                    let added = self.merge(&key, page.items);
                    // What came is drawn, above what's there.
                    if let Some(w) = self.st.lock().unwrap().window.get_mut(&key) {
                        w.shown = w.shown() + added;
                    }
                    self.merge_reactions(&key, page.reactions);
                    self.merge_votes(&key, page.votes);
                    self.forget_deleted(&key, &page.gone);
                    let next = page.older.filter(|t| *t != token);
                    {
                        let mut st = self.st.lock().unwrap();
                        st.older_failed.remove(&key);
                        st.older.insert(key.clone(), next.clone());
                    }
                    match next {
                        Some(t) if added == 0 && self.current().as_ref() == Some(&key) => token = t,
                        _ => break,
                    }
                }
                // Quietly: a server in the room may be down. Scrolling up
                // tries again after a while.
                Err(e) => {
                    tracing::info!("couldn't load older messages of {}: {e:#}", key.1);
                    self.st.lock().unwrap().older_failed.insert(key.clone(), Instant::now());
                    break;
                }
            }
        }
        self.show_messages().await;
        self.ui(|u| u.set_loading_history(false));
        self.trim_newest(&key).await;
    }

    /// `text` as `account` sends it: Settings → Writing, and the account's
    /// own style and rules (see its page in Settings).
    pub(crate) fn written(&self, account: Option<AccountId>, text: &str) -> String {
        let keep: Vec<String> = self.st.lock().unwrap().mentions.iter().map(|(n, _)| n.clone()).collect();
        self.written_with(account, text, &keep)
    }

    fn written_with(&self, account: Option<AccountId>, text: &str, keep: &[String]) -> String {
        let (fix, unify) = {
            let st = self.settings.lock().unwrap();
            (st.light_fixes, st.unify_writing)
        };
        let (style, own) = {
            let st = self.st.lock().unwrap();
            let w = account.and_then(|a| st.writing.get(&a).cloned()).unwrap_or_default();
            // The account's own rules first, then the list of the vault it's kept in.
            let vault = account.and_then(|a| st.account_vaults.get(&a)).and_then(|v| st.own_words.get(v)).map(|t| writing::Words::parse(t)).unwrap_or_default();
            (w.style(unify), writing::Words::parse(&w.words).then(vault))
        };
        writing::tidy_keeping(text, fix, style.as_ref(), &own, keep)
    }

    /// [`Self::written`], keeping each of `keep` just as it is (an AI
    /// account's reply, with the names it pings).
    pub(crate) fn written_keeping(&self, account: Option<AccountId>, text: &str, keep: &[String]) -> String {
        self.written_with(account, text, keep)
    }

    /// The room on screen, which is where what's sent goes. A room clicked
    /// a moment ago is on screen before [`Ctl::current`] has moved to it.
    pub(crate) async fn shown_room(&self) -> Option<(RoomKey, matrix_sdk::Room)> {
        let shown = self.read(|u| u.get_current_room().to_string()).await?;
        self.room_shown(&shown).await
    }

    async fn room_shown(&self, shown: &str) -> Option<(RoomKey, matrix_sdk::Room)> {
        let id = OwnedRoomId::try_from(shown).ok()?;
        let account = self.st.lock().unwrap().account?;
        let room = self.mgr.client(account).await?.get_room(&id)?;
        Some(((account, id), room))
    }

    /// Sends `text`, going by what was on screen as Enter was pressed.
    pub(crate) async fn send(&self, typed: String, seen: OnScreen) {
        // The room still being left has the reply, edit and files on screen.
        let open = self.st.lock().unwrap().room.clone();
        let Some((same, editing, reply_to)) = seen.settle(open.as_deref()) else {
            // An edit of another room's message: kept, not posted here.
            self.ui(move |u| {
                if u.get_draft().is_empty() {
                    u.set_draft(s(typed));
                }
            });
            return;
        };
        let text = emoji::replace_open_shortcodes(typed.trim());
        // Settings → Writing, done quietly as it goes out.
        let account = self.st.lock().unwrap().account;
        let text = self.written(account, &text);
        // Files waiting to go: the text is their caption.
        let files = {
            let mut st = self.st.lock().unwrap();
            if editing.is_none() && same && st.room == open { std::mem::take(&mut st.pending_files) } else { Vec::new() }
        };
        let Some((key, room)) = self.room_shown(&seen.room).await else {
            release_pending(files);
            return;
        };
        // What's sent shows at the end: back there from further up.
        if same && (!text.is_empty() || !files.is_empty()) {
            self.jump_latest().await;
            self.ui(|u| u.set_last_read_seen(true));
        }
        // "/hidden" with files waiting: they go as hidden events, the rest
        // of the text their caption.
        let (hidden, text) = match text.strip_prefix("/hidden") {
            Some(rest) if !files.is_empty() && (rest.is_empty() || rest.starts_with(' ')) => (true, rest.trim().to_owned()),
            _ => (false, text),
        };
        if !files.is_empty() {
            self.st.lock().unwrap().reply_to = None;
            self.ui(|u| {
                u.set_reply_to(s(""));
                u.set_pending_files(ModelRc::default());
                u.set_stick_bottom(true);
            });
            if self.st.lock().unwrap().typing_sent.take().is_some() {
                let r = room.clone();
                tokio::spawn(async move { r.typing_notice(false).await });
            }
            #[cfg(target_os = "android")]
            let picked = files.clone();
            self.send_files(room, files, text, reply_to, hidden).await;
            #[cfg(target_os = "android")]
            droid::release_picked(&picked);
            return;
        }
        if text.is_empty() {
            return;
        }
        // Only `:name:` of one of your stickers: that sticker.
        let sticker = {
            let st = self.st.lock().unwrap();
            if editing.is_none() { st.stickers.iter().map(|(_, x)| x).find(|x| stickers::find(std::slice::from_ref(x), &text).is_some()).cloned() } else { None }
        };
        if let Some(sticker) = sticker {
            self.post_sticker(&room, sticker, reply_to).await;
            return;
        }
        // "/typst …": sent typeset, as a picture (when Typst is on).
        if let Some(src) = text.strip_prefix("/typst").filter(|r| r.starts_with([' ', '\n']))
            && self.settings.lock().unwrap().typst
            && editing.is_none()
        {
            let src = src.trim().to_owned();
            self.send_typst(&room, src, text.clone()).await;
            return;
        }
        // "/hidden text": sent as an event other apps don't show.
        if let Some(rest) = text.strip_prefix("/hidden ").map(str::trim).filter(|r| !r.is_empty())
            && editing.is_none()
        {
            self.ui(|u| u.set_stick_bottom(true));
            let shown = self.settings.lock().unwrap().show_hidden;
            match timeline::send_hidden(&room, rest, None, None).await {
                Ok(_) if shown => self.status(""),
                Ok(_) => self.status("Sent as a hidden event: only apps that show hidden events see it (Settings → Show hidden events)."),
                Err(e) => self.status(format!("Couldn't send the hidden event: {e:#}")),
            }
            return;
        }
        // The clear command opens its confirmation instead of being posted.
        let clear = self.settings.lock().unwrap().clear_command.trim().to_owned();
        if !clear.is_empty() && text.eq_ignore_ascii_case(&clear) && editing.is_none() {
            // Moderators clear everyone's; anyone else clears their own.
            match clear_rights(&room).await {
                (true, _) => self.ui(|u| {
                    u.set_clear_own(false);
                    u.set_clear_open(true);
                }),
                (false, true) => self.ui(|u| {
                    u.set_clear_own(true);
                    u.set_clear_open(true);
                }),
                _ => self.status("This room doesn't let you delete messages."),
            }
            return;
        }
        if self.st.lock().unwrap().typing_sent.take().is_some() {
            let r = room.clone();
            tokio::spawn(async move { r.typing_notice(false).await });
        }
        self.st.lock().unwrap().reply_to = None;
        self.ui(|u| {
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_status(s(""));
        });

        if let Some(target) = editing {
            // A picture, video or file: its caption changes, the file stays.
            let file = self.find(&key, target.as_str()).is_some_and(|m| m.media.as_ref().is_some_and(|x| !x.linked));
            let done = if file { timeline::edit_caption(&room, &target, &text).await } else { timeline::edit_text(&room, &target, &text).await };
            if let Err(e) = done {
                self.status(format!("Not saved: {e:#}"));
            }
            return;
        }
        // A file's link goes as that file, nothing uploaded.
        if let Some(link) = files::parse_link(&text)
            && self.send_file_link(&room, link, reply_to.as_deref()).await
        {
            return;
        }
        if let Some(cmd) = ModAction::parse_command(&text) {
            match cmd {
                Ok(action) => match action.apply(&room).await {
                    Ok(()) => self.status(format!("Done: {action}")),
                    Err(e) => self.status(format!("Failed: {e}")),
                },
                Err(e) => self.status(format!("{e}")),
            }
            return;
        }
        // Show it straight away (dimmed), then swap in the server's copy.
        let me = room.own_user_id().to_owned();
        let account = self.mgr.accounts().await.into_iter().find(|a| a.id == key.0);
        // As the server's copy will show it: your name and picture in this
        // room (always saved here), else your account's. The account's could
        // still be loading, which left the name and picture blank until the
        // server's copy came.
        let mine = timeline::member_profile(&room, &me).await;
        let local = OwnedEventId::try_from(format!("{}{}", timeline::LOCAL_ECHO, &whisker_core::vault::random_secret()[..12]))
            .expect("valid local event id");
        // People picked from @-suggestions, still named in the text.
        let picked: Vec<(String, OwnedUserId)> = {
            let mut st = self.st.lock().unwrap();
            // The box was emptied as it went.
            st.draft.clear();
            std::mem::take(&mut st.mentions)
        }
        .into_iter().filter(|(n, _)| text.contains(n.as_str())).collect();
        let item = HistoryItem {
            bot: false,
            event_id: local.clone(),
            sender: me,
            sender_name: mine.0.or_else(|| account.as_ref().and_then(|a| a.profile_name.clone())),
            sender_avatar: mine.1.or_else(|| account.and_then(|a| a.avatar)),
            body: text.clone(),
            ts: matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now(),
            reply_to: reply_to.clone(),
            media: None,
            edited: false,
            notice: false,
            member: None,
            thread: None,
            pills: picked.iter().map(|(n, u)| (n.clone(), u.to_string())).collect(),

            shield: None,
            details: Vec::new(),
            dev_only: false,
            poll: None,
        };
        self.merge(&key, vec![item]);
        self.ui(|u| u.set_stick_bottom(true));
        self.append_last(&key).await;

        // Picked @-mentions become links (pills in other apps) and are
        // listed in the message so those people get notified.
        match timeline::send_text(&room, &text, reply_to.as_deref(), &picked).await {
            Ok(real) => self.settle_echo(&key, &local, Some(real)).await,
            Err(e) => {
                self.settle_echo(&key, &local, None).await;
                self.status(format!("Not sent: {e:#}"));
                // Give the text back so nothing is lost.
                self.ui(move |u| {
                    if u.get_draft().is_empty() {
                        u.set_draft(s(text));
                    }
                });
            }
        }
    }

    /// Sends the file a pasted link points at as a picture, video or file
    /// message, without uploading it again. False when the link isn't to a
    /// file (or to a message this account can't see), so it goes as text.
    pub(crate) async fn send_file_link(&self, room: &matrix_sdk::Room, link: FileLink, reply_to: Option<&matrix_sdk::ruma::EventId>) -> bool {
        let client = room.client();
        match link {
            FileLink::Media(mxc) => {
                self.status("Sending the file…");
                let file = match files::probe(&client, &mxc).await {
                    Ok(f) => f,
                    Err(e) => {
                        self.status(format!("Couldn't open that file link: {e:#}"));
                        let text = mxc.to_string();
                        self.ui(move |u| {
                            if u.get_draft().is_empty() {
                                u.set_draft(s(text));
                            }
                        });
                        return true;
                    }
                };
                // A picture's or video's size (so it gets its space before
                // it loads), a video's length, and its preview frame.
                let mut details = files::Details::default();
                match file.kind() {
                    MediaKind::Image if file.size.is_none_or(|n| n <= MAX_LINKED_PICTURE_BYTES) => {
                        details.size = timeline::download(&client, &MediaSource::Plain(mxc.clone()), None).await.ok().and_then(|b| {
                            image::ImageReader::new(std::io::Cursor::new(b)).with_guessed_format().ok()?.into_dimensions().ok()
                        });
                    }
                    MediaKind::Video => {
                        self.status("Reading the video…");
                        let posters = self.settings.lock().unwrap().link_posters;
                        if let Some((info, poster)) = files::look_at_video(&client, &mxc, posters).await {
                            details.size = Some((info.width, info.height));
                            details.duration = info.duration;
                            if let Some(p) = poster {
                                self.status("Sending the preview frame…");
                                details.thumbnail = files::upload_poster(&client, &p).await.inspect_err(|e| tracing::warn!("couldn't upload the preview frame: {e:#}")).ok();
                            }
                        }
                    }
                    _ => {}
                }
                match files::send_linked(room, &mxc, &file, &details, reply_to).await {
                    Ok(_) => self.status(""),
                    Err(e) => self.status(format!("Not sent: {e:#}")),
                }
                true
            }
            FileLink::Event(from, event) => {
                let from = match OwnedRoomId::try_from(from.as_str()) {
                    Ok(id) => Some(id),
                    Err(_) => match matrix_sdk::ruma::OwnedRoomAliasId::try_from(from.as_str()) {
                        Ok(alias) => client.resolve_room_alias(&alias).await.ok().map(|r| r.room_id),
                        Err(_) => None,
                    },
                };
                let Some(from) = from.and_then(|id| client.get_room(&id)) else { return false };
                let opts = self.settings.lock().unwrap().upload.clone();
                self.status("Sending the file…");
                match files::share_file_of(&from, &event, room, reply_to, &opts).await {
                    Ok(Some(_)) => {
                        self.status("");
                        true
                    }
                    Ok(None) => {
                        self.status("");
                        false
                    }
                    Err(e) => {
                        // Not sent as the link either: say why, and give the text back.
                        self.status(format!("Not sent: {e:#}"));
                        let text = format!("https://matrix.to/#/{}/{event}", from.room_id());
                        self.ui(move |u| {
                            if u.get_draft().is_empty() {
                                u.set_draft(s(text));
                            }
                        });
                        true
                    }
                }
            }
        }
    }

    /// Replaces a locally shown message with the server's copy (`real`), or
    /// drops it (`None`: sending failed, or the copy arrived through sync first).
    pub(crate) async fn settle_echo(&self, key: &RoomKey, local: &OwnedEventId, real: Option<OwnedEventId>) {
        let keep = {
            let mut st = self.st.lock().unwrap();
            let Some(list) = st.messages.get_mut(key) else { return };
            let synced = real.as_ref().is_some_and(|r| list.iter().any(|m| &m.event_id == r));
            match (real, synced) {
                (Some(real), false) => {
                    if let Some(m) = list.iter_mut().find(|m| &m.event_id == local) {
                        m.event_id = real.clone();
                    }
                    Some(real)
                }
                _ => {
                    list.retain(|m| &m.event_id != local);
                    None
                }
            }
        };
        if self.current().as_ref() != Some(key) {
            return;
        }
        let row = match &keep {
            Some(real) => self.rows(key).await.into_iter().find(|r| &r.item.event_id == real),
            None => None,
        };
        let (px, local) = (self.avatars.clone(), local.to_string());
        self.ui(move |_| {
            ui::with(|m| {
                let Some(i) = ui::index_of(&m.messages, &local) else { return };
                match &row {
                    Some(r) => {
                        let item = m.message(r, &px);
                        m.messages.set_row_data(i, item);
                    }
                    None => {
                        m.messages.remove(i);
                    }
                }
            });
        });
    }

    /// Picks files to send. They wait above the message box, so a caption
    /// can be typed (and a reply picked) first; Enter sends them.
    pub(crate) async fn attach(&self) {
        if self.current_room().await.is_none() {
            return;
        }
        let paths = pick_paths("Send files", &[], true).await;
        if paths.is_empty() {
            return;
        }
        self.st.lock().unwrap().pending_files.extend(paths);
        self.show_pending_files();
        // Not on a phone: the keyboard would cover the files just added.
        self.ui(|u| {
            if !u.global::<Prefs>().get_touch() {
                u.set_focus_request(u.get_focus_request() + 1);
            }
        });
    }

    /// Opens the room's whole description in a window of its own, with
    /// its formatting (big rooms keep pages of rules there).
    pub(crate) async fn open_topic(&self) {
        let shown = self.read(|u| (u.get_current_room_name().to_string(), u.get_current_room_topic_full().to_string())).await;
        let (name, mut text) = shown.unwrap_or_default();
        if let Some((_, room)) = self.current_room().await {
            let full = whisker_core::rooms::topic(&room).await;
            if !full.trim().is_empty() {
                text = full;
            }
        }
        self.ui(move |u| {
            let text = if text.trim().is_empty() { "This room has no description.".to_owned() } else { text };
            u.set_topic_title(s(name));
            u.set_topic_blocks(ui::blocks(&text));
            u.set_topic_text(s(text));
            u.set_topic_open(true);
        });
    }

    /// Saves the picture whose menu was used as a sticker called `name`.
    /// "Create a poll": `answers` one per line.
    pub(crate) async fn create_poll(&self, question: String, answers: String, disclosed: bool, multi: bool) {
        let Some(key) = self.current() else { return };
        let Some(room) = self.mgr.client(key.0).await.and_then(|c| c.get_room(&key.1)) else { return };
        let answers: Vec<String> = answers.lines().map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned).collect();
        let max = if multi { answers.len() } else { 1 };
        self.ui(|u| u.set_poll_error(s("")));
        match whisker_core::polls::send_poll(&room, &question, &answers, disclosed, max).await {
            Ok(_) => self.ui(|u| u.set_poll_open(false)),
            Err(e) => {
                let e = format!("{e:#}");
                self.ui(move |u| u.set_poll_error(s(e)));
            }
        }
    }

    pub(crate) async fn save_sticker(&self, name: String) {
        let Some(media) = self.st.lock().unwrap().sticker_from.clone() else { return };
        if self.st.lock().unwrap().sticker_as_emoji {
            return self.save_emoji(name, media).await;
        }
        let sticker = match Sticker::from_media(&name, &media) {
            Ok(x) => x,
            Err(e) => {
                let m = format!("{e:#}");
                return self.ui(move |u| u.set_sticker_error(s(m)));
            }
        };
        let Some(vault) = self.spell_vault().await else {
            return self.ui(|u| u.set_sticker_error(s("Unlock an account first.")));
        };
        if let Err(e) = self.keep_sticker(vault, false, sticker.clone()).await {
            let m = format!("Couldn't save it: {e:#}");
            return self.ui(move |u| u.set_sticker_error(s(m)));
        }
        self.status(format!("Saved as :{}: (type it to send it)", sticker.name));
    }

    /// Adds `item` to the vault's stickers (or, `emoji`, its custom emoji),
    /// in place of one of the same name, and closes the save dialog.
    pub(crate) async fn keep_sticker(&self, vault: VaultId, emoji: bool, item: Sticker) -> anyhow::Result<()> {
        let key = if emoji { stickers::EMOJI_KEY } else { stickers::VAULT_KEY };
        let mut list: Vec<Sticker> = self.mgr.extra(&vault, key).await.unwrap_or_default();
        list.retain(|x| x.name != item.name);
        list.push(item.clone());
        list.sort_by(|a, b| a.name.cmp(&b.name));
        self.mgr.set_extra(&vault, key, &list).await?;
        // A new file under this name: the old one kept isn't it.
        let pic = if emoji { format!("emoji:{}", item.name) } else { item.name.clone() };
        let _ = self.mgr.set_extra(&vault, &stickers::file_key(&pic), &serde_json::Value::Null).await;
        {
            let mut st = self.st.lock().unwrap();
            let kept = st.vault_stickers.entry(vault).or_default();
            if emoji {
                kept.1 = list;
            } else {
                kept.0 = list;
            }
            st.sticker_pics.remove(&pic);
            st.sticker_from = None;
        }
        self.ui(|u| u.set_sticker_save_open(false));
        self.sticker_vault_changed(true);
        Ok(())
    }

    /// Saves `media` as a custom emoji called `name`: a plain file (an
    /// encrypted picture is uploaded again as a plain copy, its metadata
    /// taken out).
    pub(crate) async fn save_emoji(&self, name: String, mut media: timeline::Media) {
        let fail = |m: String| self.ui(move |u| u.set_sticker_error(s(m)));
        if stickers::clean_name(&name).is_none() {
            return fail("Use letters, numbers, - or _ for the name.".into());
        }
        let Some(vault) = self.spell_vault().await else { return fail("Unlock an account first.".into()) };
        if matches!(media.source, MediaSource::Encrypted(_)) {
            let Some(account) = self.st.lock().unwrap().account else { return };
            let Some(client) = self.mgr.client(account).await else { return };
            self.ui(|u| u.set_sticker_error(s("Uploading a plain copy…")));
            let bytes = match timeline::download(&client, &media.source, None).await {
                Ok(b) => b,
                Err(e) => return fail(format!("Couldn't get the picture: {e:#}")),
            };
            let (name2, opts) = (media.name.clone(), self.settings.lock().unwrap().upload.clone());
            let Ok(prepared) = tokio::task::spawn_blocking(move || whisker_core::upload::prepare(&name2, bytes, &opts, None)).await else { return };
            if let Some(why) = prepared.unclean {
                return fail(format!("Not saved: {why}."));
            }
            match client.media().upload(&prepared.mime, prepared.data, None).await {
                Ok(r) => {
                    media.source = MediaSource::Plain(r.content_uri);
                    media.mime = Some(prepared.mime.to_string());
                }
                Err(e) => return fail(format!("Couldn't upload it: {e}")),
            }
        }
        let emoji = match Sticker::from_media(&name, &media) {
            Ok(x) => x,
            Err(e) => return fail(format!("{e:#}")),
        };
        if let Err(e) = self.keep_sticker(vault, true, emoji.clone()).await {
            return fail(format!("Couldn't save it: {e:#}"));
        }
        self.status(format!("Saved as the emoji :{}: (type it in a message, or react with it)", emoji.name));
    }

    /// Notes which vault each signed-in account is kept in.
    pub(crate) async fn note_account_vaults(&self) {
        let map: HashMap<AccountId, VaultId> = self.mgr.accounts().await.into_iter().map(|a| (a.id, a.vault)).collect();
        self.st.lock().unwrap().account_vaults = map;
        self.load_bookmarks().await;
    }

    /// Shows only the open account's vault's stickers and emoji, when that
    /// vault changed (or always, with `force`, after the lists did).
    pub(crate) fn sticker_vault_changed(&self, force: bool) {
        {
            let mut st = self.st.lock().unwrap();
            // Deleting a message never deletes a saved sticker's file
            // (every vault's, not only the open one's).
            whisker_core::anoncat::keep_files(st.vault_stickers.values().flat_map(|(a, b)| a.iter().chain(b)).filter_map(Sticker::file_mxc));
            let vault = st.account.and_then(|a| st.account_vaults.get(&a).cloned());
            if !force && vault == st.sticker_vault {
                return;
            }
            let (kept, emoji) = vault.as_ref().and_then(|v| st.vault_stickers.get(v).cloned()).unwrap_or_default();
            st.stickers = vault.iter().flat_map(|v| kept.iter().map(move |x| (v.clone(), x.clone()))).collect();
            st.emoji = vault.iter().flat_map(|v| emoji.iter().map(move |x| (v.clone(), x.clone()))).collect();
            if vault != st.sticker_vault {
                // Pictures are kept by name, and names repeat across vaults.
                st.sticker_pics.clear();
                st.sticker_failed_at.clear();
                st.emoji_checked.clear();
            }
            st.sticker_vault = vault;
        }
        self.emoji_changed();
    }

    /// Your custom emoji changed (or were loaded): messages and reactions
    /// use the new list, and the React menu shows them.
    pub(crate) fn emoji_changed(&self) {
        let list: Vec<(String, String)> = self.st.lock().unwrap().emoji.iter().filter_map(|(_, x)| Some((x.name.clone(), x.mxc()?.to_string()))).collect();
        timeline::set_custom_emoji(list);
        self.show_stickers();
        self.show_quick_reactions();
    }

    /// The React menu: the usual few, then your custom emoji.
    pub(crate) fn show_quick_reactions(&self) {
        let (custom, missing): (Vec<(String, String, Option<Pixels>)>, bool) = {
            let st = self.st.lock().unwrap();
            let custom = st.emoji.iter().filter_map(|(_, x)| Some((x.name.clone(), x.mxc()?.to_string(), st.sticker_pics.get(&format!("emoji:{}", x.name)).cloned().flatten()))).collect();
            (custom, st.emoji.iter().any(|(_, x)| !st.sticker_pics.contains_key(&format!("emoji:{}", x.name))))
        };
        // Their pictures, without waiting for the sticker panel to be opened
        // (shown again once they're in).
        if missing {
            self.load_sticker_pics();
        }
        self.ui(move |u| {
            let mut quick = quick_reactions();
            quick.extend(custom.iter().map(|(name, mxc, px)| QuickReaction {
                emoji: s(mxc),
                face: s(name),
                label: s(format!(":{name}:")),
                icon: px.clone().map(Image::from_rgba8).unwrap_or_default(),
            }));
            u.set_quick_reactions(ModelRc::new(VecModel::from(quick)));
        });
    }

    pub(crate) async fn remove_sticker(&self, name: String) {
        if let Some(name) = name.strip_prefix("emoji:") {
            let vault = self.st.lock().unwrap().emoji.iter().find(|(_, x)| x.name == name).map(|(v, _)| v.clone());
            if let Some(vault) = vault {
                let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::EMOJI_KEY).await.unwrap_or_default();
                list.retain(|x| x.name != name);
                if let Err(e) = self.mgr.set_extra(&vault, stickers::EMOJI_KEY, &list).await {
                    return self.status(format!("Couldn't remove it: {e:#}"));
                }
                let _ = self.mgr.set_extra(&vault, &stickers::file_key(&format!("emoji:{name}")), &serde_json::Value::Null).await;
                self.st.lock().unwrap().vault_stickers.entry(vault).or_default().1 = list;
            }
            return self.sticker_vault_changed(true);
        }
        let vault = self.st.lock().unwrap().stickers.iter().find(|(_, x)| x.name == name).map(|(v, _)| v.clone());
        if let Some(vault) = vault {
            let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::VAULT_KEY).await.unwrap_or_default();
            list.retain(|x| x.name != name);
            if let Err(e) = self.mgr.set_extra(&vault, stickers::VAULT_KEY, &list).await {
                return self.status(format!("Couldn't remove it: {e:#}"));
            }
            let _ = self.mgr.set_extra(&vault, &stickers::file_key(&name), &serde_json::Value::Null).await;
            self.st.lock().unwrap().vault_stickers.entry(vault).or_default().0 = list;
        }
        self.sticker_vault_changed(true);
    }

    pub(crate) async fn open_stickers(&self) {
        self.show_stickers();
        self.ui(|u| u.set_stickers_open(true));
    }

    /// Sends a sticker from the picker.
    pub(crate) async fn send_sticker(&self, name: String) {
        // A custom emoji: into the message being written.
        if let Some(name) = name.strip_prefix("emoji:") {
            let tag = format!(":{name}: ");
            self.ui(move |u| {
                let mut d = u.get_draft().to_string();
                if !d.is_empty() && !d.ends_with(' ') {
                    d.push(' ');
                }
                d.push_str(&tag);
                u.set_draft(s(&d));
                u.set_cursor_at(d.len() as i32);
                u.set_cursor_request(u.get_cursor_request() + 1);
                u.set_stickers_open(false);
            });
            return;
        }
        let Some((key, room)) = self.shown_room().await else { return };
        let reply_to = if self.current().as_ref() == Some(&key) { self.st.lock().unwrap().reply_to.clone() } else { None };
        let sticker = self.st.lock().unwrap().stickers.iter().find(|(_, x)| x.name == name).map(|(_, x)| x.clone());
        self.ui(|u| u.set_stickers_open(false));
        if let Some(sticker) = sticker {
            self.post_sticker(&room, sticker, reply_to).await;
        }
    }

    /// Typesets `src` and posts it as a picture (as a reply when one is
    /// being written), its source as the picture's text for apps that show
    /// no pictures. On failure the message goes back in the box.
    pub(crate) async fn send_typst(&self, room: &matrix_sdk::Room, src: String, typed: String) {
        let give_back = |c: &Self, why: String| {
            c.status(format!("Not sent: {why}"));
            let typed = typed.clone();
            c.ui(move |u| {
                if u.get_draft().is_empty() {
                    u.set_draft(s(&typed));
                }
            });
        };
        self.status("Typesetting…");
        let img = match typeset::render_async(src.clone()).await {
            Ok(i) => i,
            Err(e) => return give_back(self, e),
        };
        let Some(png) = tokio::task::spawn_blocking(move || typeset::png(&img)).await.ok().flatten() else {
            return give_back(self, "the picture couldn't be made".into());
        };
        let opts = self.settings.lock().unwrap().upload.clone();
        let Ok(prepared) = tokio::task::spawn_blocking(move || whisker_core::upload::prepare("typst.png", png, &opts, None)).await else { return };
        let reply_to = self.st.lock().unwrap().reply_to.take();
        self.ui(|u| {
            u.set_reply_to(s(""));
            u.set_stick_bottom(true);
        });
        self.status("Sending…");
        let sent = match whisker_core::upload::upload(room, prepared, false, |_| {}).await {
            Ok(mut m) => {
                // Its text is the source (what apps without pictures show,
                // and a picture's description), as a caption: the file's
                // name stays in `filename`, or Element shows a file to
                // download instead of the picture (see docs/CLIENT_COMPAT.md).
                if let matrix_sdk::ruma::events::room::message::MessageType::Image(c) = &mut m {
                    let name = std::mem::replace(&mut c.body, src.chars().take(4000).collect());
                    c.filename = Some(name);
                }
                whisker_core::upload::post_reply(room, m, reply_to.as_deref()).await.map(drop)
            }
            Err(e) => Err(e),
        };
        match sent {
            Ok(()) => self.status(""),
            Err(e) => give_back(self, format!("{e:#}")),
        }
    }

    /// Posts a sticker, as a reply when one is being written.
    pub(crate) async fn post_sticker(&self, room: &matrix_sdk::Room, sticker: Sticker, reply_to: Option<OwnedEventId>) {
        self.st.lock().unwrap().reply_to = None;
        self.ui(|u| {
            u.set_reply_to(s(""));
            u.set_stick_bottom(true);
        });
        let always_encrypt = self.settings.lock().unwrap().upload.always_encrypt;
        let kept = self.kept_file(&sticker.name).await;
        let sent = match whisker_core::stickers::for_room(room, &sticker, always_encrypt, kept).await.and_then(|s| s.message()) {
            Ok(m) => whisker_core::upload::post_reply(room, m, reply_to.as_deref()).await.map(drop),
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            self.status(format!("Couldn't send the sticker: {e:#}"));
        }
    }

    /// The picker's rows, loading pictures not seen yet.
    pub(crate) fn show_stickers(&self) {
        // (name, picture, is a custom emoji)
        let (rows, missing): (Vec<(String, Option<Pixels>, bool)>, bool) = {
            let st = self.st.lock().unwrap();
            let mut rows: Vec<(String, Option<Pixels>, bool)> = st.stickers.iter().map(|(_, x)| (x.name.clone(), st.sticker_pics.get(&x.name).cloned().flatten(), false)).collect();
            rows.extend(st.emoji.iter().map(|(_, x)| (x.name.clone(), st.sticker_pics.get(&format!("emoji:{}", x.name)).cloned().flatten(), true)));
            let missing = st.stickers.iter().any(|(_, x)| !st.sticker_pics.contains_key(&x.name)) || st.emoji.iter().any(|(_, x)| !st.sticker_pics.contains_key(&format!("emoji:{}", x.name)));
            (rows, missing)
        };
        if missing {
            self.load_sticker_pics();
        }
        self.ui(move |u| {
            let items: Vec<StickerItem> = rows.iter().map(|(n, p, e)| StickerItem { name: s(n), picture: p.clone().map(Image::from_rgba8).unwrap_or_default(), emoji: *e }).collect();
            u.set_stickers(ModelRc::new(VecModel::from(items)));
        });
    }

    /// The vault a saved sticker (`name`) or emoji (`emoji:name`) is in.
    pub(crate) fn sticker_vault_of(&self, shown_as: &str) -> Option<VaultId> {
        let st = self.st.lock().unwrap();
        match shown_as.strip_prefix("emoji:") {
            Some(n) => st.emoji.iter().find(|(_, x)| x.name == n).map(|(v, _)| v.clone()),
            None => st.stickers.iter().find(|(_, x)| x.name == shown_as).map(|(v, _)| v.clone()),
        }
    }

    /// A saved sticker's or emoji's file, as kept in its vault.
    pub(crate) async fn kept_file(&self, shown_as: &str) -> Option<Vec<u8>> {
        let vault = self.sticker_vault_of(shown_as)?;
        let packed: String = self.mgr.extra(&vault, &stickers::file_key(shown_as)).await?;
        stickers::unpack(&packed)
    }

    /// A custom emoji's file uploaded again from the vault's copy, and the
    /// emoji pointed at it: its file on the server was deleted (anoncat
    /// deletes yours when you take back a reaction carrying it). Messages
    /// and reactions sent before keep the old address.
    pub(crate) async fn reupload_emoji(&self, name: &str) -> bool {
        let shown_as = format!("emoji:{name}");
        let (Some(vault), Some(bytes)) = (self.sticker_vault_of(&shown_as), self.kept_file(&shown_as).await) else { return false };
        let Some(account) = self.st.lock().unwrap().account else { return false };
        let Some(client) = self.mgr.client(account).await else { return false };
        let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::EMOJI_KEY).await.unwrap_or_default();
        let Some(e) = list.iter_mut().find(|x| x.name == name) else { return false };
        let up = match stickers::upload_plain(&client, e, bytes).await {
            Ok(u) => u,
            Err(e) => {
                tracing::info!("couldn't upload :{name}: again ({e:#})");
                return false;
            }
        };
        let Ok(source) = serde_json::to_value(MediaSource::Plain(up)) else { return false };
        e.source = source;
        if self.mgr.set_extra(&vault, stickers::EMOJI_KEY, &list).await.is_err() {
            return false;
        }
        self.st.lock().unwrap().vault_stickers.entry(vault).or_default().1 = list;
        self.sticker_vault_changed(true);
        true
    }

    /// Downloads the pictures of stickers not shown yet, then shows them.
    pub(crate) fn load_sticker_pics(&self) {
        // (where its picture is kept, the sticker or emoji)
        let want: Vec<(String, Sticker)> = {
            let st = self.st.lock().unwrap();
            st.stickers
                .iter()
                .map(|(_, x)| (x.name.clone(), x))
                .chain(st.emoji.iter().map(|(_, x)| (format!("emoji:{}", x.name), x)))
                .filter(|(k, _)| !st.sticker_pics.contains_key(k))
                .filter(|(k, _)| st.sticker_failed_at.get(k).is_none_or(|t| t.elapsed() >= RETRY_FAILED_PREVIEW))
                .map(|(k, x)| (k, x.clone()))
                .collect()
        };
        let Some(account) = self.st.lock().unwrap().account else { return };
        if want.is_empty() {
            return;
        }
        let from = self.st.lock().unwrap().sticker_vault.clone();
        // Marked as loading (no picture yet) so they're asked for once.
        for (k, _) in &want {
            self.st.lock().unwrap().sticker_pics.insert(k.clone(), None);
        }
        let c = self.clone();
        self.spawn(async move {
            // Kept in the vault: shown from there, without the server.
            let mut want_online = Vec::new();
            for (k, x) in want {
                let kept: Option<String> = match &from {
                    Some(v) => c.mgr.extra(v, &stickers::file_key(&k)).await,
                    None => None,
                };
                let px = match kept.and_then(|p| stickers::unpack(&p)) {
                    Some(b) => tokio::task::spawn_blocking(move || decode(&b, 96, 96, false)).await.ok().flatten(),
                    None => None,
                };
                match px {
                    Some(p) => {
                        let mut st = c.st.lock().unwrap();
                        if st.sticker_vault != from {
                            return;
                        }
                        st.sticker_pics.insert(k.clone(), Some(p));
                        st.sticker_failed_at.remove(&k);
                        // An emoji's file is checked on the server too (once a
                        // run): a reaction is its file, so it must be there.
                        if k.starts_with("emoji:") && st.emoji_checked.insert(k.clone()) {
                            want_online.push((k, x, true));
                        }
                    }
                    None => want_online.push((k, x, false)),
                }
            }
            c.show_stickers();
            c.show_quick_reactions();
            let want = want_online;
            if want.is_empty() {
                return;
            }
            // Asked for as a vault unlocks, before its accounts are back
            // online: they're waited for. Pictures asked for then, while
            // nothing could come, used to stay "coming" until restarted.
            let mut client = None;
            for _ in 0..60 {
                client = c.mgr.client(account).await;
                if client.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let Some(client) = client else {
                let mut st = c.st.lock().unwrap();
                for (k, _, shown) in &want {
                    if *shown {
                        st.emoji_checked.remove(k);
                        continue;
                    }
                    if matches!(st.sticker_pics.get(k), Some(None)) {
                        st.sticker_pics.remove(k);
                        st.sticker_failed_at.insert(k.clone(), Instant::now());
                    }
                }
                return;
            };
            for (k, x, shown) in want {
                let Ok(src) = x.source() else { continue };
                // An emoji already shown from the vault: is its file still on
                // the server (not a copy kept on this device)?
                if shown {
                    let req = matrix_sdk::media::MediaRequestParameters { source: src, format: matrix_sdk::media::MediaFormat::File };
                    if let Err(e) = client.media().get_media_content(&req, false).await {
                        let e = format!("{e:#}");
                        if e.contains("404") || e.contains("NOT_FOUND") || e.contains("not found") {
                            tracing::info!("the file of :{}: is gone from the server; uploading it again", x.name);
                            c.reupload_emoji(&x.name).await;
                        } else {
                            c.st.lock().unwrap().emoji_checked.remove(&k);
                        }
                    }
                    continue;
                }
                // Tried a few times: a server not answering yet (just back
                // online) or busy for a moment.
                let mut px = None;
                for wait in [0, 3, 10] {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    match timeline::download(&client, &src, None).await {
                        Ok(b) => {
                            // Kept in the vault from now on.
                            if b.len() <= stickers::MAX_KEPT_FILE
                                && let Some(v) = &from
                                && let Err(e) = c.mgr.set_extra(v, &stickers::file_key(&k), &stickers::pack(&b)).await
                            {
                                tracing::info!("couldn't keep the file of :{}: in the vault ({e:#})", x.name);
                            }
                            px = tokio::task::spawn_blocking(move || decode(&b, 96, 96, false)).await.ok().flatten();
                            break;
                        }
                        Err(e) => tracing::info!("couldn't fetch the picture of :{}: ({e:#})", x.name),
                    }
                }
                let mut st = c.st.lock().unwrap();
                // Not one from a vault switched away from meanwhile.
                if st.sticker_vault != from {
                    return;
                }
                match px {
                    Some(p) => {
                        st.sticker_pics.insert(k.clone(), Some(p));
                        st.sticker_failed_at.remove(&k);
                    }
                    // Not marked as coming: asked for again when next shown,
                    // a minute on.
                    None => {
                        st.sticker_pics.remove(&k);
                        st.sticker_failed_at.insert(k, Instant::now());
                    }
                }
            }
            c.show_stickers();
            c.show_quick_reactions();
        });
    }

    /// The vault to keep your own additions in: the open account's, else
    /// the last one unlocked.
    pub(crate) async fn spell_vault(&self) -> Option<VaultId> {
        let v = match self.current() {
            Some(key) => self.vault_of(key.0).await,
            None => None,
        };
        v.or_else(|| self.st.lock().unwrap().active_vault.clone())
    }

    pub(crate) async fn cancel_reply(&self) {
        self.st.lock().unwrap().reply_to = None;
    }

    /// Takes a waiting file off the list.
    pub(crate) fn remove_pending_file(&self, index: i32) {
        {
            let mut st = self.st.lock().unwrap();
            if let Ok(i) = usize::try_from(index)
                && i < st.pending_files.len()
            {
                release_pending(vec![st.pending_files.remove(i)]);
            }
        }
        self.show_pending_files();
    }

    pub(crate) fn show_pending_files(&self) {
        let names: Vec<SharedString> = self
            .st
            .lock()
            .unwrap()
            .pending_files
            .iter()
            .map(|p| {
                s(p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default())
            })
            .collect();
        self.ui(move |u| u.set_pending_files(ModelRc::new(VecModel::from(names))));
    }

    /// Uploads `paths` (a few at once) and posts them in order: the first as
    /// a reply to `reply_to`, the last with `caption` under it.
    pub(crate) async fn send_files(
        &self,
        room: matrix_sdk::Room,
        paths: Vec<PathBuf>,
        caption: String,
        reply_to: Option<OwnedEventId>,
        hidden: bool,
    ) {
        let opts = self.settings.lock().unwrap().upload.clone();
        let ticket = self.uploads_start();
        // Uploads at once are limited by size as well as number: each file
        // is held in memory a few times over while it's prepared, encrypted
        // and sent, so several big videos at once can run out of memory.
        let slots = Arc::new(tokio::sync::Semaphore::new(UPLOADS_AT_ONCE));
        let room_for = Arc::new(tokio::sync::Semaphore::new(UPLOAD_MB_AT_ONCE as usize));
        let shown = Arc::new(Mutex::new(Uploads {
            total: paths.len(),
            ..Default::default()
        }));
        let count = paths.len();
        let mut jobs = Vec::new();
        for (i, path) in paths.into_iter().enumerate() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (me, room, opts, slots, shown, room_for) = (
                self.clone(),
                room.clone(),
                opts.clone(),
                slots.clone(),
                shown.clone(),
                room_for.clone(),
            );
            jobs.push((
                name.clone(),
                tokio::spawn(async move {
                    // Its size in MB (a file bigger than the whole allowance goes alone).
                    let mb = std::fs::metadata(&path).map_or(1, |m| (m.len() / 1_048_576).max(1)).min(UPLOAD_MB_AT_ONCE) as u32;
                    let _room = room_for.acquire_many_owned(mb).await;
                    let _slot = slots.acquire_owned().await;
                    let progress = {
                        let (me, shown) = (me.clone(), shown.clone());
                        move |pct: u8| {
                            let line = {
                                let mut u = shown.lock().unwrap();
                                u.active.insert(i, (name.clone(), pct));
                                u.line()
                            };
                            me.status(line);
                        }
                    };
                    progress(0);
                    let r = me.stoppable(ticket, timeline::upload_file(&room, &path, &opts, progress)).await;
                    shown.lock().unwrap().active.remove(&i);
                    r
                }),
            ));
        }
        let mut failed = Vec::new();
        let mut stopped = 0;
        for (i, (name, job)) in jobs.into_iter().enumerate() {
            let reply = if i == 0 { reply_to.as_deref() } else { None };
            let r = match job.await {
                Ok(Err(e)) if e.to_string() == "cancelled" => {
                    stopped += 1;
                    continue;
                }
                // Hidden: an event other apps don't show, carrying the file.
                Ok(Ok(message)) if hidden => {
                    let caption = if i + 1 == count { caption.as_str() } else { "" };
                    timeline::send_hidden(&room, caption, Some(message), None).await.map(drop)
                }
                Ok(Ok(message)) => {
                    let message = if i + 1 == count {
                        whisker_core::upload::with_caption(message, &caption)
                    } else {
                        message
                    };
                    whisker_core::upload::post_reply(&room, message, reply)
                        .await
                        .map(drop)
                }
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            };
            let line = {
                let mut u = shown.lock().unwrap();
                u.done += 1;
                u.line()
            };
            match r {
                Ok(()) => self.status(line),
                Err(e) => failed.push(format!("{name}: {e:#}")),
            }
        }
        self.uploads_end();
        if stopped > 0 {
            failed.push(format!("{stopped} not sent (stopped)"));
        }
        match failed.as_slice() {
            [] => self.status(""),
            [one] => self.status(format!("Couldn't send {one}")),
            many => self.status(format!(
                "Couldn't send {} files. {}",
                many.len(),
                many.join("; ")
            )),
        }
        // The caption isn't lost when the file carrying it failed.
        if !failed.is_empty() && !caption.is_empty() {
            self.ui(move |u| {
                if u.get_draft().is_empty() {
                    u.set_draft(s(caption));
                }
            });
        }
    }

    pub(crate) fn find(&self, key: &RoomKey, id: &str) -> Option<HistoryItem> {
        let st = self.st.lock().unwrap();
        let in_chat = st.messages.get(key).and_then(|l| l.iter().find(|m| m.event_id.as_str() == id));
        // Or a file from the room panel's list, sent long before what's loaded.
        let in_files = || st.files.as_ref().filter(|f| &f.key == key).and_then(|f| f.items.iter().find(|m| m.event_id.as_str() == id));
        in_chat.or_else(in_files).cloned()
    }

    /// A link clicked anywhere: a person's opens their profile, a room's
    /// opens it (or a preview), anything else is a web link.
    pub(crate) async fn open_any_link(&self, l: String) {
        match room_link(&l) {
            Some(RoomLink::User(user)) => self.profile_requested(user).await,
            Some(RoomLink::Room(target, via)) => self.open_preview(target, via).await,
            None => self.open_web_link(l).await,
        }
    }

    /// A person named in message `m` was clicked (or tapped): a reply to the
    /// message, with them mentioned in it, as to greet them.
    pub(crate) async fn greet(&self, m: &HistoryItem, user: OwnedUserId) {
        let name = ui::people(m).into_iter().find(|(_, u)| u == user.as_str()).map_or_else(|| user.to_string(), |(n, _)| n);
        let label = format!("{}: {}", ui::short_name(m.sender_label()), m.body.lines().next().unwrap_or_default());
        let id = m.event_id.to_string();
        // What's in the box now: the copy kept here can be stale (a sent
        // message's text stayed in it, and came back with the name).
        let typed = self.read(|u| u.get_draft().to_string()).await.unwrap_or_default();
        let new = {
            let mut st = self.st.lock().unwrap();
            st.reply_to = Some(m.event_id.clone());
            let mut new = typed;
            if !new.is_empty() && !new.ends_with(char::is_whitespace) {
                new.push(' ');
            }
            new.push_str(&name);
            new.push(' ');
            st.mentions.push((name, user));
            st.draft = new.clone();
            new
        };
        self.ui(move |u| {
            u.set_editing(s(""));
            u.set_reply_label(s(label));
            u.set_reply_to(s(&id));
            u.set_draft(s(&new));
            u.set_cursor_at(new.len() as i32);
            u.set_cursor_request(u.get_cursor_request() + 1);
        });
    }
}

/// What was on screen as a message was sent. Changing rooms and calling an
/// edit off show there first, so a quick Enter goes by what you saw.
pub(crate) struct OnScreen {
    pub(crate) room: String,
    pub(crate) editing: String,
    pub(crate) reply_to: String,
}

impl OnScreen {
    /// Whether the room on screen is the `open` one, and the message being
    /// edited and replied to there. `None`: the edit is of a message in the
    /// room just left, so there's nothing right to do with it here.
    pub(crate) fn settle(&self, open: Option<&matrix_sdk::ruma::RoomId>) -> Option<(bool, Option<OwnedEventId>, Option<OwnedEventId>)> {
        let same = open.is_some_and(|r| r.as_str() == self.room);
        if !same && !self.editing.is_empty() {
            return None;
        }
        let id = |t: &str| OwnedEventId::try_from(t).ok().filter(|_| same);
        Some((same, id(&self.editing), id(&self.reply_to)))
    }
}

#[cfg(test)]
mod tests {
    use super::OnScreen;
    use matrix_sdk::ruma::room_id;

    #[test]
    fn a_send_goes_by_what_was_on_screen() {
        let seen = |room: &str, editing: &str, reply_to: &str| OnScreen { room: room.into(), editing: editing.into(), reply_to: reply_to.into() };
        let old = room_id!("!old:x.org");
        // Called off: a message of its own, not an edit.
        assert_eq!(seen("!old:x.org", "", "").settle(Some(old)), Some((true, None, None)));
        let (same, editing, reply) = seen("!old:x.org", "$e:x.org", "").settle(Some(old)).unwrap();
        assert!(same && editing.unwrap() == "$e:x.org" && reply.is_none());
        // Another room clicked: the reply was to the room being left.
        assert_eq!(seen("!new:x.org", "", "$r:x.org").settle(Some(old)), Some((false, None, None)));
        // And an edit from there isn't posted here.
        assert_eq!(seen("!new:x.org", "$e:x.org", "").settle(Some(old)), None);
    }
}
