//! The open room's messages: which are shown, paging and merging what arrives.

use crate::*;

impl Ctl {
    /// Builds display rows for a room's cached messages (thread replies
    /// left out: they show in the thread panel).
    pub(crate) async fn rows(&self, key: &RoomKey) -> Vec<MsgRow> {
        self.rows_for(key, None).await
    }

    /// Rows for the main timeline (`thread` None) or for one thread: its
    /// first message and the replies.
    pub(crate) async fn rows_for(&self, key: &RoomKey, thread: Option<&OwnedEventId>) -> Vec<MsgRow> {
        self.rows_sel(key, thread, Rows::All).await
    }

    /// [`rows_for`], building only the rows `sel` asks for: a new message
    /// needs the newest few, a changed one only itself. The main lock is
    /// held only to copy the room out and to look up each built row's
    /// pictures and marks, not while the whole room is sorted through: a
    /// busy room's every message, reaction and loaded picture rebuilt all
    /// of it with the lock held, and the window waited on it.
    pub(crate) async fn rows_sel(&self, key: &RoomKey, thread: Option<&OwnedEventId>, sel: Rows<'_>) -> Vec<MsgRow> {
        let client = self.mgr.client(key.0).await;
        let me: Option<OwnedUserId> = client.as_ref().and_then(|c| c.user_id().map(ToOwned::to_owned));
        let (show_events, dev_mode, show_hidden) = {
            let p = self.settings.lock().unwrap();
            (p.show_events || p.developer_mode, p.developer_mode, p.show_hidden)
        };
        let (mut msgs, reactions_raw, marks) = {
            let st = self.st.lock().unwrap();
            (
                st.messages.get(key).cloned().unwrap_or_default(),
                st.reactions.get(key).cloned().unwrap_or_default(),
                st.marks.get(key).cloned().unwrap_or_default(),
            )
        };
        // What each reply points at, from everything loaded (replies to
        // messages not shown here still say what they were; a hidden event
        // only when those are shown).
        let targets: HashSet<&OwnedEventId> = msgs.iter().filter_map(|m| m.reply_to.as_ref()).collect();
        let replied: HashMap<OwnedEventId, (String, String)> = msgs
            .iter()
            .filter(|o| targets.contains(&o.event_id) && (show_hidden || !o.is_hidden_event()))
            .map(|o| (o.event_id.clone(), (o.sender_label().to_owned(), first_line(&o.body).to_owned())))
            .collect();
        drop(targets);
        // Hidden events only with "Show hidden events" (developer mode
        // doesn't show them), and nothing about them otherwise: not in a
        // thread's count or its latest line either.
        msgs.retain(|m| if m.is_hidden_event() { show_hidden } else { !m.dev_only || dev_mode });
        // Thread replies: how many each thread has, and the newest.
        let mut threads: HashMap<OwnedEventId, (usize, String)> = HashMap::new();
        for m in &msgs {
            if let Some(root) = &m.thread {
                let t = threads.entry(root.clone()).or_default();
                t.0 += 1;
                let mut shown = m.clone();
                // Attachments hidden in Settings → Filters show as a line instead.
                filters::screen(&mut shown);
                t.1 = format!("{}: {}", shown.sender_label(), first_line(&shown.body));
            }
        }
        match thread {
            None => msgs.retain(|m| m.thread.is_none()),
            Some(root) => msgs.retain(|m| &m.event_id == root || m.thread.as_ref() == Some(root)),
        }
        drop_repeat_joins(&mut msgs);
        // Pin changes stay (as in Element): a click goes to the message.
        // They're the only notices about another message.
        if !show_events {
            msgs.retain(|m| !m.notice || m.reply_to.is_some());
        }
        let names: HashMap<&OwnedUserId, &str> = msgs.iter().map(|m| (&m.sender, m.sender_label())).collect();
        // Reactions per message: each emoji once, in the order first used.
        let mut reactions: HashMap<&OwnedEventId, Vec<(String, usize, bool, String)>> = HashMap::new();
        let mut counted = HashSet::new();
        for r in &reactions_raw {
            if !counted.insert((&r.target, &r.key, &r.sender)) {
                continue;
            }
            let list = reactions.entry(&r.target).or_default();
            let who = names.get(&r.sender).map(|n| n.to_string()).unwrap_or_else(|| r.sender.localpart().to_owned());
            match list.iter_mut().find(|x| x.0 == r.key) {
                Some(x) => {
                    x.1 += 1;
                    x.2 |= me.as_ref() == Some(&r.sender);
                    x.3 = format!("{}, {who}", x.3);
                }
                None => list.push((r.key.clone(), 1, me.as_ref() == Some(&r.sender), who)),
            }
        }
        // Each reader goes on the message they read up to, or (if that one
        // isn't shown, e.g. a hidden room event) the last one before it.
        let index: HashMap<&OwnedEventId, usize> = msgs.iter().enumerate().map(|(i, m)| (&m.event_id, i)).collect();
        let mut readers: HashMap<usize, Vec<(String, String, Option<OwnedMxcUri>)>> = HashMap::new();
        for mark in &marks {
            let at = index.get(&mark.event_id).copied().or_else(|| {
                let ts = mark.ts?;
                msgs.iter().rposition(|m| m.ts <= ts)
            });
            if let Some(i) = at {
                let name = mark.name.clone().unwrap_or_else(|| mark.user.localpart().to_owned());
                readers.entry(i).or_default().push((mark.user.to_string(), name, mark.avatar.clone()));
            }
        }
        let range = match sel {
            Rows::All => 0..msgs.len(),
            Rows::Tail(n) => msgs.len().saturating_sub(n)..msgs.len(),
            Rows::One(id) => match index.get(id) {
                Some(&i) => i..i + 1,
                None => return Vec::new(),
            },
        };
        let st = self.st.lock().unwrap();
        range
            .map(|i| {
                let m = &msgs[i];
                let prev = i.checked_sub(1).map(|p| &msgs[p]);
                let day = match prev {
                    Some(p) if local(p.ts).map(|t| t.date_naive()) == local(m.ts).map(|t| t.date_naive()) => String::new(),
                    _ => day_label(m.ts),
                };
                let first = !day.is_empty()
                    || m.reply_to.is_some()
                    || prev.is_none_or(|p| p.notice || p.sender != m.sender || i64::from(m.ts.get()) - i64::from(p.ts.get()) > 5 * 60 * 1000);
                let reply = m.reply_to.as_ref().map(|r| match replied.get(r) {
                    Some((name, text)) => (name.clone(), text.clone()),
                    None => match st.reply_cache.get(r) {
                        Some(Some((name, text))) => (name.clone(), first_line(text).to_owned()),
                        _ => ("↪".to_owned(), "an earlier message".to_owned()),
                    },
                });
                let mut item = m.clone();
                // Attachments hidden in Settings → Filters show as a line instead.
                filters::screen(&mut item);
                MsgRow {
                    picture: st.pictures.get(&m.event_id).cloned().flatten(),
                    picture_failed: matches!(st.pictures.get(&m.event_id), Some(None)),
                    picture_error: st.picture_errors.get(&m.event_id).cloned().unwrap_or_default(),
                    link_card: st.link_cards.get(&m.event_id).cloned(),
                    checked: st.checked.contains(&m.event_id),
                    bookmarked: Ctl::is_bookmarked(&st, key, &m.event_id),
                    frames: st.animations.get(&m.event_id).cloned(),
                    mine: me.as_ref() == Some(&m.sender),
                    first,
                    day,
                    reply,
                    readers: readers.remove(&i).unwrap_or_default(),
                    reactions: reactions.remove(&m.event_id).unwrap_or_default(),
                    poll: m.poll.as_ref().map(|p| {
                        let votes: Vec<&whisker_core::polls::Vote> = st.votes.get(key).map(|l| l.iter().filter(|v| v.poll == m.event_id).collect()).unwrap_or_default();
                        let t = whisker_core::polls::tally(p, &m.sender, &votes, me.as_ref());
                        ui::PollView {
                            options: p.answers.iter().enumerate().map(|(i, (id, text))| (id.clone(), text.clone(), t.counts[i], t.mine[i])).collect(),
                            voters: t.voters,
                            ended: t.ended,
                            disclosed: p.disclosed,
                            can_end: me.as_ref() == Some(&m.sender) && !t.ended,
                            max: p.max_selections,
                        }
                    }),
                    thread: if thread.is_none() { threads.remove(&m.event_id) } else { None },
                    trust: st.trust.get(&(key.0, m.sender.clone())).copied().unwrap_or_default(),
                    item,
                }
            })
            .collect()
    }

    /// Redraws the whole open room (on switching rooms or loading history).
    pub(crate) async fn show_messages(&self) {
        self.show_messages_counted().await;
    }

    /// Shows the rest of the open room's rows a few at a time, older ones
    /// going in above the ones already there.
    pub(crate) async fn grow_messages(&self, key: &RoomKey) {
        // Built once for all the steps (each step used to build the whole
        // room again); what changes meanwhile is drawn as it comes, and
        // once more at the end.
        let rows = self.rows(key).await;
        let mut stepped = false;
        loop {
            if self.current().as_ref() != Some(key) {
                return;
            }
            let total = self.show_rows(key, rows.clone()).await;
            let more = {
                let mut st = self.st.lock().unwrap();
                match st.row_limit {
                    Some(n) if n < total => {
                        st.row_limit = Some(n + ROWS_STEP);
                        true
                    }
                    _ => {
                        st.row_limit = None;
                        false
                    }
                }
            };
            if !more {
                // Anything that changed while opening.
                if stepped {
                    self.show_messages().await;
                }
                return;
            }
            stepped = true;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Draws the open room; says how many rows it has in all (more than are
    /// drawn while it's still opening).
    pub(crate) async fn show_messages_counted(&self) -> usize {
        let Some(key) = self.current() else {
            self.ui(|_| {
                ui::with(|m| m.messages.set_vec(Vec::new()));
            });
            return 0;
        };
        let rows = self.rows(&key).await;
        self.show_rows(&key, rows).await
    }

    /// Draws `rows` (the open room's, as built) as [`show_messages_counted`].
    pub(crate) async fn show_rows(&self, key: &RoomKey, mut rows: Vec<MsgRow>) -> usize {
        let key = key.clone();
        // Only the window's rows (see `Win`).
        let (above, below) = {
            let mut st = self.st.lock().unwrap();
            let w = st.window.entry(key.clone()).or_default();
            w.cut(&mut rows, |r| &r.item.event_id);
            (w.above, w.below)
        };
        let total = rows.len();
        self.fetch_reply_targets(&key, &rows);
        if let Some(n) = self.st.lock().unwrap().row_limit
            && total > n
        {
            rows.drain(..total - n);
        }
        self.fetch_trust(key.0, rows.iter().filter(|r| !r.mine && !r.item.notice).map(|r| r.item.sender.clone()));
        self.fetch_avatars(
            key.0,
            rows.iter()
                .filter_map(|r| r.item.sender_avatar.clone())
                .chain(rows.iter().flat_map(|r| r.readers.iter().filter_map(|x| x.2.clone())))
                .chain(rows.iter().flat_map(|r| r.reactions.iter().filter_map(|x| ui::custom_reaction(&x.0))))
                .chain(rows.iter().flat_map(|r| ui::custom_emoji(&r.item).map(|(_, m)| m).collect::<Vec<_>>())),
        );
        let items: Vec<HistoryItem> = rows.iter().map(|r| r.item.clone()).collect();
        self.fetch_pictures(&key, &items);
        let (px, older) = (self.avatars.clone(), self.st.lock().unwrap().older.get(&key).cloned().flatten().is_some());
        let anchor_top = std::mem::take(&mut self.st.lock().unwrap().anchor_top);
        // Worked out here, not on the UI thread (it reads every message).
        let sigs: Vec<u64> = rows.iter().map(|r| ui::row_sig(r, &px)).collect();
        self.ui(move |u| {
            if anchor_top {
                u.set_anchor_top(true);
            }
            ui::with(|m| {
                let items = m.message_rows(&rows, &sigs, &px);
                ui::sync_rows(&m.messages, items, |a, b| a.id == b.id);
            });
            u.set_has_older(older && above == 0);
            u.set_has_above(above > 0);
            u.set_has_newer(below > 0);
        });
        total
    }

    /// Scrolled near the top of what's drawn, with loaded rows above it:
    /// the next ones are drawn there, then (once they're in place) as many
    /// of the newest drawn stop being drawn.
    pub(crate) async fn window_up(&self) {
        let Some(key) = self.current() else { return };
        {
            let mut st = self.st.lock().unwrap();
            if st.window_moving {
                return;
            }
            let Some(w) = st.window.get_mut(&key) else { return };
            if w.above == 0 {
                return;
            }
            w.shown = w.shown() + w.above.min(WINDOW_STEP);
            st.window_moving = true;
        }
        self.show_messages().await;
        self.trim_newest(&key).await;
        self.st.lock().unwrap().window_moving = false;
    }

    /// More than [`WINDOW`] drawn after going up: the newest drawn rows stop
    /// being drawn, a moment later so the rows that came in above are in
    /// place first (the view doesn't move).
    pub(crate) async fn trim_newest(&self, key: &RoomKey) {
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let mut st = self.st.lock().unwrap();
            let Some(w) = st.window.get_mut(key) else { return };
            if w.drawn.len() <= WINDOW {
                return;
            }
            w.end = Some(w.drawn[WINDOW - 1].clone());
            w.shown = WINDOW;
            st.anchor_top = true;
        }
        if self.current().as_ref() == Some(key) {
            self.show_messages().await;
        }
    }

    /// Scrolled near the bottom of what's drawn, with newer rows loaded but
    /// not drawn: the next ones are drawn, then as many of the oldest drawn
    /// stop being drawn.
    pub(crate) async fn window_down(&self) {
        let Some(key) = self.current() else { return };
        let rows = self.rows(&key).await;
        {
            let mut st = self.st.lock().unwrap();
            if st.window_moving {
                return;
            }
            let Some(w) = st.window.get_mut(&key) else { return };
            let Some(end) = w.end.as_ref().and_then(|e| rows.iter().position(|r| &r.item.event_id == e)) else { return };
            let k = (rows.len() - 1 - end).min(WINDOW_STEP);
            if k == 0 {
                return;
            }
            let last = end + k;
            w.end = (last + 1 < rows.len()).then(|| rows[last].item.event_id.clone());
            w.shown = w.shown() + k;
            st.anchor_top = true;
            st.window_moving = true;
        }
        self.show_messages().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        if let Some(w) = self.st.lock().unwrap().window.get_mut(&key) {
            w.shown = WINDOW;
        }
        if self.current().as_ref() == Some(&key) {
            self.show_messages().await;
        }
        self.st.lock().unwrap().window_moving = false;
    }

    /// Back to the newest messages (the ↓ button, or sending something).
    pub(crate) async fn jump_latest(&self) {
        let Some(key) = self.current() else { return };
        let was_back = self.st.lock().unwrap().window.remove(&key).is_some_and(|w| w.end.is_some());
        if was_back {
            self.show_messages().await;
        }
        self.ui(|u| u.set_stick_bottom(true));
    }

    /// Draws the rows around `target` (loaded, but maybe not drawn), so it
    /// can be scrolled to.
    pub(crate) async fn window_around(&self, key: &RoomKey, target: &OwnedEventId) {
        let rows = self.rows(key).await;
        let Some(at) = rows.iter().position(|r| &r.item.event_id == target) else { return };
        let mut st = self.st.lock().unwrap();
        let w = st.window.entry(key.clone()).or_default();
        if w.drawn.contains(target) {
            return;
        }
        let last = (at + WINDOW / 2).min(rows.len() - 1);
        w.end = (last + 1 < rows.len()).then(|| rows[last].item.event_id.clone());
        w.shown = WINDOW;
        st.anchor_top = true;
    }

    /// Fetches the messages that `rows` reply to and that aren't loaded, so
    /// the reply line can say who and what, then redraws.
    pub(crate) fn fetch_reply_targets(&self, key: &RoomKey, rows: &[MsgRow]) {
        let wanted: Vec<OwnedEventId> = {
            let mut st = self.st.lock().unwrap();
            let have: HashSet<OwnedEventId> = st.messages.get(key).map(|l| l.iter().map(|m| m.event_id.clone()).collect()).unwrap_or_default();
            // Newest replies first, a screenful at a time.
            let mut seen = HashSet::new();
            let wanted: Vec<OwnedEventId> = rows
                .iter()
                .rev()
                .filter_map(|r| r.item.reply_to.clone())
                .filter(|id| {
                    !have.contains(id)
                        && !st.reply_cache.contains_key(id)
                        && st.reply_failed.get(id).is_none_or(|t| t.elapsed() >= REPLY_RETRY)
                        && seen.insert(id.clone())
                })
                .take(30)
                .collect();
            for id in &wanted {
                st.reply_cache.insert(id.clone(), None);
            }
            wanted
        };
        if wanted.is_empty() {
            return;
        }
        let (c, key) = (self.clone(), key.clone());
        let locks = self.locks.load(std::sync::atomic::Ordering::SeqCst);
        self.spawn(async move {
            let Some(room) = c.mgr.client(key.0).await.and_then(|cl| cl.get_room(&key.1)) else { return };
            let mut found = false;
            for id in wanted {
                // The room was left: the rest can wait until it's open again.
                if c.current().as_ref() != Some(&key) {
                    let mut st = c.st.lock().unwrap();
                    if c.locks.load(std::sync::atomic::Ordering::SeqCst) == locks && st.reply_cache.get(&id) == Some(&None) {
                        st.reply_cache.remove(&id);
                    }
                    continue;
                }
                match timeline::message_text(&room, &id).await {
                    Ok(got) => {
                        let mut st = c.st.lock().unwrap();
                        // Locked meanwhile: decrypted text doesn't go back
                        // into memory, or onto the screen.
                        if c.locks.load(std::sync::atomic::Ordering::SeqCst) != locks {
                            return;
                        }
                        st.reply_cache.insert(id, Some(got));
                        found = true;
                    }
                    Err(e) => {
                        tracing::debug!("couldn't fetch the replied-to message {id}: {e:#}");
                        // Not "being fetched" for ever: tried again later.
                        let mut st = c.st.lock().unwrap();
                        if c.locks.load(std::sync::atomic::Ordering::SeqCst) == locks {
                            st.reply_cache.remove(&id);
                            st.reply_failed.insert(id, Instant::now());
                        }
                    }
                }
            }
            if found && c.current().as_ref() == Some(&key) {
                c.show_messages().await;
            }
        });
    }

    /// A click on a reply's line: scrolls to the message it answers,
    /// loading older history until it's there; one that isn't in this
    /// view (in a thread, say, or too far back) shows in a window of its own.
    pub(crate) async fn jump_to(&self, key: &RoomKey, room: &matrix_sdk::Room, target: OwnedEventId) {
        if self.scroll_to(key, &target).await {
            let id = target.to_string();
            return self.ui(move |u| u.set_jump_id(s(id)));
        }
        self.show_message_alone(room, target).await;
    }

    /// Loads (a few pages back at most) and draws the message `target` of
    /// the open room, ready to scroll to: whether it's there. The pages are
    /// drawn once, at the end, not one by one on the way.
    pub(crate) async fn scroll_to(&self, key: &RoomKey, target: &OwnedEventId) -> bool {
        let target = target.clone();
        let loaded = |c: &Self| c.st.lock().unwrap().messages.get(key).is_some_and(|l| l.iter().any(|m| m.event_id == target));
        if !loaded(self) && self.current().as_ref() == Some(key) && !self.take_walked(key, &target) {
            if let Some((_, room)) = self.current_room().await.filter(|(k, _)| k == key) {
                self.ui(|u| u.set_loading_history(true));
                for _ in 0..JUMP_LOOKS {
                    if self.current().as_ref() != Some(key) || !matches!(self.older_page(key, &room).await, Ok(true)) || loaded(self) {
                        break;
                    }
                }
                self.ui(|u| u.set_loading_history(false));
            }
        }
        if loaded(self) && self.current().as_ref() == Some(key) {
            // All of it drawn (a room that's still opening draws a few at a
            // time), then scrolled to if it's a row here.
            self.st.lock().unwrap().row_limit = None;
            self.window_around(key, &target).await;
            self.show_messages().await;
            return self.rows(key).await.iter().any(|r| r.item.event_id == target);
        }
        false
    }

    /// One more stretch of the open room's older history ([`GO_BACK_PAGE`]
    /// messages), kept but not drawn: whether there's more before it.
    pub(crate) async fn older_page(&self, key: &RoomKey, room: &matrix_sdk::Room) -> anyhow::Result<bool> {
        let Some(Some(token)) = self.st.lock().unwrap().older.get(key).cloned() else { return Ok(false) };
        let page = timeline::history(room, Some(token.clone()), GO_BACK_PAGE).await?;
        self.merge(key, page.items);
        self.merge_reactions(key, page.reactions);
        self.merge_votes(key, page.votes);
        self.forget_deleted(key, &page.gone);
        let next = page.older.filter(|t| *t != token);
        let mut st = self.st.lock().unwrap();
        st.older_failed.remove(key);
        st.older.insert(key.clone(), next.clone());
        Ok(next.is_some())
    }

    /// The pages the room's files search already went through, from the
    /// oldest message here back to `target`, added at once instead of
    /// asked for again one by one. Whether `target` is here now.
    pub(crate) fn take_walked(&self, key: &RoomKey, target: &OwnedEventId) -> bool {
        let pages: Vec<timeline::Page> = {
            let st = self.st.lock().unwrap();
            let Some(f) = st.files.as_ref().filter(|f| &f.key == key) else { return false };
            let Some(list) = st.messages.get(key) else { return false };
            let Some((from, to)) = walked_span(&f.walked, list, target) else { return false };
            f.walked[from..=to].to_vec()
        };
        let older = pages.last().and_then(|p| p.older.clone());
        for p in pages {
            self.merge(key, p.items);
            self.merge_reactions(key, p.reactions);
            self.merge_votes(key, p.votes);
            self.forget_deleted(key, &p.gone);
        }
        let mut st = self.st.lock().unwrap();
        // Unless trimming left a gap (then it's fetched afresh).
        if st.older.contains_key(key) {
            st.older_failed.remove(key);
            st.older.insert(key.clone(), older);
        }
        st.messages.get(key).is_some_and(|l| l.iter().any(|m| &m.event_id == target))
    }

    /// Loads older messages, page after page, until `m` is among them (a
    /// file far back, from the room's files), saying how far it's got;
    /// then draws the messages around it. Another "Go to", or leaving the
    /// room, stops it. Whether it got there.
    pub(crate) async fn go_back_to(&self, key: &RoomKey, room: &matrix_sdk::Room, m: &HistoryItem) -> bool {
        let run = {
            let mut st = self.st.lock().unwrap();
            st.going_back += 1;
            st.going_back
        };
        let target = m.event_id.clone();
        let loaded = |c: &Self| c.st.lock().unwrap().messages.get(key).is_some_and(|l| l.iter().any(|x| x.event_id == target));
        let when = day_label(m.ts);
        let mut pages = 0usize;
        self.ui(|u| u.set_loading_history(true));
        while !loaded(self) && !self.take_walked(key, &target) {
            if self.current().as_ref() != Some(key) || self.st.lock().unwrap().going_back != run || pages >= GO_BACK_PAGES {
                break;
            }
            match self.older_page(key, room).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    self.ui(|u| {
                        u.set_loading_history(false);
                        u.set_files_note(s(""));
                    });
                    self.status(format!("Couldn't go further back: {e:#}"));
                    return false;
                }
            }
            pages += 1;
            // Said in the files list too: on a phone it covers the chat.
            let at = self.st.lock().unwrap().messages.get(key).and_then(|l| l.first().map(|x| day_label(x.ts))).unwrap_or_default();
            let note = format!("Going back to {when}… (at {at})");
            self.status(note.clone());
            self.ui(move |u| u.set_files_note(s(note)));
        }
        self.ui(|u| {
            u.set_loading_history(false);
            u.set_files_note(s(""));
        });
        self.status("");
        loaded(self) && self.scroll_to(key, &m.event_id).await
    }

    /// Asks the server to delete our files from a message just deleted, in
    /// the background (anoncat; elsewhere there are none).
    pub(crate) fn delete_files(&self, room: &matrix_sdk::Room, files: Vec<String>) {
        if files.is_empty() {
            return;
        }
        let client = room.client();
        self.spawn(async move { whisker_core::anoncat::delete_files(&client, &files).await });
    }

    /// A message that isn't in the loaded part of the room, on its own.
    pub(crate) async fn show_message_alone(&self, room: &matrix_sdk::Room, target: OwnedEventId) {
        let locks = self.locks.load(std::sync::atomic::Ordering::SeqCst);
        let cached = self.st.lock().unwrap().reply_cache.get(&target).cloned().flatten();
        let got = match cached {
            Some(g) => Some(g),
            None => match timeline::message_text(room, &target).await {
                Ok(g) => {
                    let mut st = self.st.lock().unwrap();
                    // Locked while it was fetched: nothing is kept or shown.
                    if self.locks.load(std::sync::atomic::Ordering::SeqCst) != locks {
                        return;
                    }
                    st.reply_cache.insert(target.clone(), Some(g.clone()));
                    drop(st);
                    Some(g)
                }
                Err(e) => {
                    tracing::debug!("couldn't fetch the replied-to message {target}: {e:#}");
                    None
                }
            },
        };
        match got {
            Some((name, text)) => self.ui(move |u| {
                u.set_topic_title(s(format!("Message from {name}")));
                u.set_topic_blocks(ui::blocks(&text));
                u.set_topic_text(s(text));
                u.set_topic_open(true);
            }),
            None => self.status("Couldn't load that message: it may have been deleted, or your server doesn't have it."),
        }
    }

    /// Appends the newest message of the open room without redrawing the rest.
    pub(crate) async fn append_last(&self, key: &RoomKey) {
        // Scrolled back with newer rows not drawn: the new one isn't either.
        if self.st.lock().unwrap().window.get(key).is_some_and(|w| w.end.is_some()) {
            self.ui(|u| u.set_has_newer(true));
            return;
        }
        // The newest few, in the server's order: a message that came in
        // just after one sent here, but was said before it, goes above it.
        let tail = self.rows_sel(key, None, Rows::Tail(ORDER_TAIL)).await;
        let Some(last) = tail.last().cloned() else { return };
        self.fetch_avatars(key.0, last.item.sender_avatar.clone());
        self.fetch_pictures(key, std::slice::from_ref(&last.item));
        let px = self.avatars.clone();
        self.ui(move |_| {
            ui::with(|m| {
                let items: Vec<MessageItem> = tail.iter().map(|r| m.message(r, &px)).collect();
                let at: Vec<Option<usize>> = items.iter().map(|it| ui::index_of(&m.messages, &it.id)).collect();
                let n = m.messages.row_count();
                // From the first of them already shown, to the end.
                let first = at.iter().position(Option::is_some);
                let start = at.iter().flatten().min().copied();
                let fits = start.is_some_and(|s| (s..n).all(|i| m.messages.row_data(i).is_some_and(|r| items.iter().any(|it| it.id == r.id))));
                match (first, start) {
                    (Some(first), Some(start)) if fits => {
                        for (k, item) in items.into_iter().skip(first).enumerate() {
                            let i = start + k;
                            if i < m.messages.row_count() {
                                if m.messages.row_data(i).as_ref() != Some(&item) {
                                    m.messages.set_row_data(i, item);
                                }
                            } else {
                                m.messages.push(item);
                            }
                        }
                    }
                    _ => {
                        let Some(item) = items.into_iter().last() else { return };
                        match ui::index_of(&m.messages, &item.id) {
                            Some(i) => m.messages.set_row_data(i, item),
                            None => m.messages.push(item),
                        }
                    }
                }
            });
        });
    }

    /// Redraws one message of `key` if that room is open.
    pub(crate) fn update_message(&self, key: &RoomKey, id: &OwnedEventId) {
        let c = self.clone();
        let (key, id) = (key.clone(), id.clone());
        self.spawn(async move {
            if c.current().as_ref() != Some(&key) {
                return;
            }
            c.show_thread().await;
            let Some(row) = c.rows_sel(&key, None, Rows::One(&id)).await.pop() else { return };
            // Its picture too: a message that came undecryptable (a file sent
            // from another of our devices, before its key had come) is only
            // now a picture or video, and nothing else would fetch it until
            // the room was loaded again (it stayed a blank box till a restart).
            c.fetch_pictures(&key, std::slice::from_ref(&row.item));
            let px = c.avatars.clone();
            c.ui(move |_| {
                ui::with(|m| {
                    if let Some(i) = ui::index_of(&m.messages, row.item.event_id.as_str()) {
                        let item = m.message(&row, &px);
                        m.messages.set_row_data(i, item);
                    }
                });
            });
        });
    }

    /// A room being left lets go of what was scrolled back to: all but its
    /// newest messages, with their pictures, animations and link cards.
    /// Kept, days of a busy room stayed in memory (decoded pictures and
    /// every frame of every animation) until a new message happened to
    /// come there, and coming back drew all of it again.
    pub(crate) fn let_go(&self, key: &RoomKey) {
        let mut st = self.st.lock().unwrap();
        // Decoded pictures and animations are kept only for the last few
        // rooms left (coming back to one is instant); further back they're
        // decoded again from the cache when the room opens. Kept for every
        // room visited, memory grew with each one until lock.
        st.left_rooms.retain(|k| k != key);
        st.left_rooms.push_back(key.clone());
        while st.left_rooms.len() > PICTURES_KEPT_FOR {
            let Some(old) = st.left_rooms.pop_front() else { break };
            let ids: Vec<OwnedEventId> = st.messages.get(&old).map(|l| l.iter().map(|m| m.event_id.clone()).collect()).unwrap_or_default();
            for id in ids {
                st.pictures.remove(&id);
                st.animations.remove(&id);
            }
        }
        let Some(list) = st.messages.get_mut(key) else { return };
        if list.len() <= KEEP_PER_ROOM {
            return;
        }
        let gone: Vec<OwnedEventId> = list.drain(..list.len() - KEEP_PER_ROOM).map(|m| m.event_id).collect();
        Self::forget_shown(&mut st, key, &gone);
    }

    /// Messages dropped from a room's cache take their pictures,
    /// animations and link cards with them (trimmed without them, those
    /// stayed in memory until lock), and older history starts after a gap:
    /// fetched afresh when the room opens.
    pub(crate) fn forget_shown(st: &mut State, key: &RoomKey, gone: &[OwnedEventId]) {
        st.older.remove(key);
        for id in gone {
            st.pictures.remove(id);
            st.animations.remove(id);
            st.link_cards.remove(id);
            st.picture_tries.remove(id);
            st.picture_errors.remove(id);
            st.picture_failed_at.remove(id);
        }
    }

    /// Fetches a room's newest history again after messages may have been
    /// missed (see `ClientEvent::Gap`) and shows it if the room is open.
    /// If that fails, it's fetched again when the room is next opened.
    pub(crate) fn fill_gap(&self, key: RoomKey) {
        let c = self.clone();
        self.spawn(async move {
            let Some(room) = c.mgr.client(key.0).await.and_then(|cl| cl.get_room(&key.1)) else { return };
            let page = match timeline::history(&room, None, PAGE).await {
                Ok(p) => p,
                Err(e) => return tracing::info!("couldn't fetch {} again after a gap: {e:#}", key.1),
            };
            c.mgr.note_history(key.0, &key.1, &page.items);
            c.merge(&key, page.items);
            c.merge_reactions(&key, page.reactions);
            c.merge_votes(&key, page.votes);
            c.forget_deleted(&key, &page.gone);
            c.st.lock().unwrap().older.insert(key.clone(), page.older);
            if c.current().as_ref() == Some(&key) {
                c.show_messages().await;
            }
            c.refresh_rooms().await;
        });
    }

    /// Adds messages to a room's cache; returns how many were new.
    pub(crate) fn merge(&self, key: &RoomKey, items: Vec<HistoryItem>) -> usize {
        let mut st = self.st.lock().unwrap();
        // The open room keeps what was scrolled back to: trimming its
        // oldest would throw away the page just loaded, and scrolling up
        // would seem to stop.
        let open = st.account == Some(key.0) && st.room.as_ref() == Some(&key.1);
        let keep = if open { KEEP_OPEN_ROOM } else { KEEP_PER_ROOM };
        let list = st.messages.entry(key.clone()).or_default();
        let before = list.len();
        if let [one] = items.as_slice()
            && list.last().is_none_or(|l| l.ts <= one.ts)
            && !list.iter().rev().take(ORDER_TAIL * 4).any(|m| m.event_id == one.event_id)
        {
            // The usual case, one new message, the newest: added at the end,
            // without indexing and sorting the whole room. (A copy of one
            // sent here is near the end, among the newest.)
            list.extend(items);
        } else {
            let known: HashSet<OwnedEventId> = list.iter().map(|m| m.event_id.clone()).collect();
            // A message already here (one this device sent, shown at once
            // with this device's time) takes the server's time when its copy
            // comes: the order is the server's, not who saw what first.
            for new in items.iter().filter(|m| known.contains(&m.event_id)) {
                if let Some(m) = list.iter_mut().rev().find(|m| m.event_id == new.event_id) {
                    m.ts = new.ts;
                }
            }
            list.extend(items.into_iter().filter(|m| !known.contains(&m.event_id)));
            list.sort_by_key(|m| m.ts);
        }
        let added = list.len() - before;
        if list.len() > keep {
            let gone: Vec<OwnedEventId> = list.drain(..list.len() - keep).map(|m| m.event_id).collect();
            Self::forget_shown(&mut st, key, &gone);
        }
        added
    }

    /// New keys came for a room: messages shown as undecryptable there are
    /// fetched again (a burst of keys is handled once, shortly after).
    pub(crate) fn redecrypt(&self, key: RoomKey) {
        {
            let mut st = self.st.lock().unwrap();
            let locked = st.messages.get(&key).is_some_and(|l| l.iter().any(|m| timeline::is_undecryptable(&m.body)));
            if !locked || !st.redecrypting.insert(key.clone()) {
                return;
            }
        }
        let c = self.clone();
        self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            c.st.lock().unwrap().redecrypting.remove(&key);
            let Some(room) = c.mgr.client(key.0).await.and_then(|cl| cl.get_room(&key.1)) else { return };
            let Ok(page) = timeline::history(&room, None, PAGE).await else { return };
            c.mgr.note_history(key.0, &key.1, &page.items);
            c.forget_deleted(&key, &page.gone);
            let changed: Vec<OwnedEventId> = {
                let mut st = c.st.lock().unwrap();
                let Some(list) = st.messages.get_mut(&key) else { return };
                let mut changed = Vec::new();
                for new in page.items {
                    if let Some(old) = list.iter_mut().find(|m| m.event_id == new.event_id && timeline::is_undecryptable(&m.body))
                        && !timeline::is_undecryptable(&new.body)
                    {
                        changed.push(new.event_id.clone());
                        *old = new;
                    }
                }
                changed
            };
            for id in &changed {
                c.update_message(&key, id);
            }
            if !changed.is_empty() {
                c.refresh_rooms().await;
            }
        });
    }

    pub(crate) fn merge_reactions(&self, key: &RoomKey, new: Vec<timeline::Reaction>) {
        let mut st = self.st.lock().unwrap();
        let list = st.reactions.entry(key.clone()).or_default();
        let mut have: HashSet<OwnedEventId> = list.iter().map(|x| x.event_id.clone()).collect();
        for r in new {
            if have.insert(r.event_id.clone()) {
                list.push(r);
            }
        }
    }

    pub(crate) fn merge_votes(&self, key: &RoomKey, new: Vec<whisker_core::polls::Vote>) {
        let mut st = self.st.lock().unwrap();
        let list = st.votes.entry(key.clone()).or_default();
        for v in new {
            if !list.iter().any(|x| x.event_id == v.event_id) {
                list.push(v);
            }
        }
    }
}
