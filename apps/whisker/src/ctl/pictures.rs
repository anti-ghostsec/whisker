//! Pictures, link cards and animations fetched for what is shown.

use crate::*;

impl Ctl {
    /// Fetches avatars not cached yet, then redraws what shows them.
    pub(crate) fn fetch_avatars(&self, account: AccountId, mxcs: impl IntoIterator<Item = OwnedMxcUri>) {
        let wanted: Vec<OwnedMxcUri> = {
            let cache = self.avatars.lock().unwrap();
            let mut loading = self.loading.lock().unwrap();
            mxcs.into_iter().filter(|m| !cache.contains_key(m) && loading.insert(m.to_string())).collect()
        };
        if wanted.is_empty() {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(account).await else {
                return;
            };
            // Several at once: one slow server shouldn't hold up the rest.
            let mut jobs = tokio::task::JoinSet::new();
            for m in wanted {
                let (c, client) = (c.clone(), client.clone());
                jobs.spawn(async move {
                    let _slot = AVATAR_SLOTS.acquire().await;
                    // The server's small copy first; when it gives one we can't
                    // read (or none), the picture itself.
                    let thumb = timeline::thumbnail(&client, &m, AVATAR_PX).await;
                    let thumb_failed = thumb.is_err();
                    let mut px = match thumb {
                        Ok(b) => tokio::task::spawn_blocking(move || decode(&b, AVATAR_PX, AVATAR_PX, true)).await.ok().flatten(),
                        Err(_) => None,
                    };
                    let mut unreachable = thumb_failed;
                    if px.is_none() {
                        match timeline::download(&client, &MediaSource::Plain(m.clone()), None).await {
                            Ok(b) => px = tokio::task::spawn_blocking(move || decode(&b, AVATAR_PX, AVATAR_PX, true)).await.ok().flatten(),
                            Err(_) => unreachable = true,
                        }
                    }
                    drop(_slot);
                    match px {
                        Some(p) => {
                            c.avatars.lock().unwrap().insert(m.clone(), Some(p));
                            c.avatar_tries.lock().unwrap().remove(&m);
                            c.loading.lock().unwrap().remove(m.as_str());
                        }
                        // A download failed (busy server, rate limit, offline):
                        // try again by itself, sooner at first. Only a picture
                        // that came but can't be read is given up on.
                        None if unreachable => {
                            let tries = {
                                let mut t = c.avatar_tries.lock().unwrap();
                                let n = t.entry(m.clone()).or_insert(0);
                                *n = n.saturating_add(1);
                                *n
                            };
                            let wait = Duration::from_secs(match tries {
                                1 => 30,
                                2 => 60,
                                3 => 120,
                                _ => 300,
                            });
                            let c2 = c.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(wait).await;
                                c2.loading.lock().unwrap().remove(m.as_str());
                                c2.fetch_avatars(account, [m]);
                            });
                        }
                        None => {
                            c.avatars.lock().unwrap().insert(m.clone(), None);
                            c.loading.lock().unwrap().remove(m.as_str());
                        }
                    }
                });
            }
            while jobs.join_next().await.is_some() {}
            c.refresh_accounts_only().await;
            c.refresh_rooms().await;
            c.show_messages().await;
            c.show_explore().await;
        });
    }

    /// Fetches image previews for messages in the open room.
    /// Loads previews: image thumbnails, video poster frames, and whole
    /// animated GIF/WebP files (so they play). A few at a time, decoded off
    /// the network threads.
    pub(crate) fn fetch_pictures(&self, key: &RoomKey, items: &[HistoryItem]) {
        self.typeset_blocks(key, items);
        self.fetch_link_cards(key, items);
        let items = &self.resolve_links(key, items);
        let wanted: Vec<(OwnedEventId, Vec<Attempt>)> = {
            let mut guard = self.st.lock().unwrap();
            let st = &mut *guard;
            // Failed a while ago (not unreadable, just not fetched): tried
            // again whenever it's shown, at most once a minute. A failure
            // used to stay until clicked, so pictures from while a server
            // was down never came back.
            let again: Vec<OwnedEventId> = items
                .iter()
                .filter(|m| matches!(st.pictures.get(&m.event_id), Some(None)) && !st.picture_unreadable.contains(&m.event_id))
                .filter(|m| st.picture_failed_at.get(&m.event_id).is_none_or(|t| t.elapsed() >= RETRY_FAILED_PREVIEW))
                .map(|m| m.event_id.clone())
                .collect();
            for id in again {
                st.pictures.remove(&id);
                st.picture_tries.remove(&id);
                st.picture_failed_at.remove(&id);
            }
            let mut loading = self.loading.lock().unwrap();
            // Newest first: those are the ones in view when a room opens.
            items
                .iter()
                .rev()
                .filter_map(|m| {
                    let media = m.media.as_ref().filter(|x| !filters::hides(&m.sender, x))?;
                    if st.pictures.contains_key(&m.event_id) {
                        return None;
                    }
                    let attempts = preview_attempts(media);
                    (!attempts.is_empty() && loading.insert(m.event_id.to_string())).then(|| (m.event_id.clone(), attempts))
                })
                .collect()
        };
        if wanted.is_empty() {
            return;
        }
        let (c, account, room) = (self.clone(), key.0, key.1.clone());
        self.spawn(async move {
            let Some(client) = c.mgr.client(account).await else {
                // Not online yet: asked for again when next shown, instead
                // of staying "loading" for good.
                let mut loading = c.loading.lock().unwrap();
                for (id, _) in &wanted {
                    loading.remove(id.as_str());
                }
                return;
            };
            for (id, attempts) in wanted {
                let (c, client, room) = (c.clone(), client.clone(), room.clone());
                tokio::spawn(async move {
                    let _slot = PREVIEW_SLOTS.acquire().await;
                    // The room was left while this waited its turn (far back
                    // in a busy room, thousands wait): it isn't fetched for
                    // nobody, holding up the room now open. It's asked for
                    // again when its message is back on screen.
                    if c.current() != Some((account, room.clone())) {
                        c.loading.lock().unwrap().remove(id.as_str());
                        return;
                    }
                    // Each way in turn: another server may not make thumbnails,
                    // or send one we can't read.
                    let (mut decoded, mut failed) = ((None, None), false);
                    // The whole GIF couldn't be fetched (a busy server), so a
                    // still preview stands in: it's fetched again later.
                    let mut animation_missed = None;
                    // What went wrong last, shown under the picture if it
                    // never loads.
                    let mut why = None;
                    // Why what came couldn't be read as a picture.
                    let mut unreadable_why: Option<String> = None;
                    // Tried before and the server didn't answer: this time it
                    // gets as long as a file being saved does (up to a few
                    // minutes), as a slow server, or one still fetching the
                    // file from another server, starts answering late. A
                    // forward, which waits like that, got the very file a
                    // preview had given up on.
                    let patient = c.st.lock().unwrap().picture_tries.get(&id).is_some_and(|n| *n > 0);
                    for (src, thumb, what) in attempts {
                        if let (Preview::Remote, MediaSource::Plain(mxc)) = (what, &src) {
                            let poster = files::look_at_video(&client, mxc, true).await.and_then(|(_, p)| p);
                            match poster {
                                Some(p) => {
                                    decoded = (tokio::task::spawn_blocking(move || decode(&p.jpeg, 720, 600, false)).await.ok().flatten(), None);
                                    if decoded.0.is_some() {
                                        break;
                                    }
                                }
                                None => tracing::debug!("couldn't read a frame of {mxc} through the relay"),
                            }
                            continue;
                        }
                        let fetch = timeline::download_in(&client, &room, &src, thumb);
                        let got = if patient {
                            match tokio::time::timeout(PATIENT_PREVIEW, whisker_core::media_fetch::with_progress(Default::default(), fetch)).await {
                                Ok(r) => r,
                                Err(_) => Err(anyhow::anyhow!("the server took too long to answer")),
                            }
                        } else {
                            fetch.await
                        };
                        match got {
                            Ok(b) => {
                                // What came, if it isn't a picture: says what the server sent.
                                let head: Vec<u8> = b.iter().take(64).copied().collect();
                                let len = b.len();
                                let (got, err) = tokio::task::spawn_blocking(move || {
                                    let still = |b: &[u8]| decode_within(b, 720, 600, false, false);
                                    match what {
                                        Preview::Video => ((poster_of(&b).and_then(|jpeg| still(&jpeg).ok()), None), None),
                                        Preview::Animated => {
                                            let frames = ui::decode_frames(&b, 720, 600);
                                            // A still that won't read where the frames
                                            // did (a slightly broken file): the first
                                            // frame stands in, rather than "couldn't
                                            // load" over a playing picture.
                                            match (still(&b), &frames) {
                                                (Ok(px), _) => ((Some(px), frames), None),
                                                (Err(_), Some((f, _))) => ((f.first().cloned(), frames), None),
                                                (Err(e), None) => ((None, None), Some(e)),
                                            }
                                        }
                                        Preview::Still | Preview::Remote => match still(&b) {
                                            Ok(px) => ((Some(px), None), None),
                                            Err(e) => ((None, None), Some(e)),
                                        },
                                    }
                                })
                                .await
                                .unwrap_or(((None, None), None));
                                decoded = got;
                                if decoded.0.is_some() {
                                    break;
                                }
                                if let Some(e) = err {
                                    unreadable_why = Some(e);
                                }
                                tracing::warn!(
                                    "a preview of {id} ({}, thumbnail {thumb:?}, scaled) isn't a picture Whisker can read: {len} bytes, starting {}",
                                    media_address(&src),
                                    whisker_core::hex(&head)
                                );
                            }
                            // Too big for the server to preview: no
                            // preview, not a failure to try again.
                            Err(e) if whisker_core::media_fetch::is_too_large(&format!("{e:#}")) => {
                                tracing::debug!("no preview of {id}: the server says it's too large");
                            }
                            Err(e) => {
                                failed = true;
                                why = Some(format!("{e:#}"));
                                tracing::warn!(
                                    "couldn't fetch a preview of {id} ({}): {e:#}",
                                    media_address(&src)
                                );
                                if what == Preview::Animated {
                                    animation_missed = Some(src.clone());
                                }
                            }
                        }
                    }
                    // A download failed: try again a little later, as a click
                    // on "try again" would. Busy servers, rate limits and
                    // files still on their way from another server all
                    // clear up on their own; answers like "not found" can
                    // too, while the account's server is still fetching it.
                    if decoded.0.is_none() && failed {
                        let tries = {
                            let mut st = c.st.lock().unwrap();
                            let n = st.picture_tries.entry(id.clone()).or_default();
                            *n += 1;
                            *n
                        };
                        if tries < PREVIEW_TRIES {
                            drop(_slot);
                            tokio::time::sleep(Duration::from_secs(
                                (30 * 2u64.pow(u32::from(tries) - 1)).min(300),
                            ))
                            .await;
                            c.loading.lock().unwrap().remove(id.as_str());
                            let key = (account, room);
                            let item = c.st.lock().unwrap().messages.get(&key).and_then(|l| l.iter().find(|m| m.event_id == id).cloned());
                            if let Some(item) = item {
                                c.fetch_pictures(&key, &[item]);
                            }
                            return;
                        }
                    }
                    {
                        let mut st = c.st.lock().unwrap();
                        if decoded.0.is_none() && !failed {
                            st.picture_unreadable.insert(id.clone());
                            // Says which kind of picture it was and what went
                            // wrong, so a file that doesn't show can be told apart.
                            let note = match &unreadable_why {
                                Some(w) => format!("Whisker can't read this picture: {w}"),
                                None => "Whisker can't read this kind of picture".into(),
                            };
                            st.picture_errors.insert(id.clone(), note);
                        } else if decoded.0.is_none() {
                            st.picture_errors.insert(id.clone(), why.map(|w| short_reason(&w)).unwrap_or_default());
                            st.picture_failed_at.insert(id.clone(), Instant::now());
                        } else {
                            st.picture_errors.remove(&id);
                        }
                        st.pictures.insert(id.clone(), decoded.0);
                        if let Some(f) = decoded.1 {
                            st.animations.insert(id.clone(), f);
                        }
                    }
                    c.loading.lock().unwrap().remove(id.as_str());
                    c.update_message(&(account, room.clone()), &id);
                    if let Some(src) = animation_missed.filter(|_| c.st.lock().unwrap().pictures.get(&id).is_some_and(Option::is_some)) {
                        c.fetch_animation_later((account, room), id, src);
                    }
                });
            }
        });
    }

    /// Messages with ```typst code blocks, when Typst is on: typeset, shown
    /// as a card under the text (instead of a link preview). One at a time,
    /// in the order they're shown.
    pub(crate) fn typeset_blocks(&self, key: &RoomKey, items: &[HistoryItem]) {
        if !self.settings.lock().unwrap().typst {
            return;
        }
        let mut todo = Vec::new();
        {
            let mut st = self.st.lock().unwrap();
            for m in items {
                if m.media.is_some() || st.link_cards.contains_key(&m.event_id) || timeline::is_undecryptable(&m.body) {
                    continue;
                }
                let Some(src) = typeset::blocks(&m.body) else { continue };
                st.link_cards.insert(m.event_id.clone(), ui::LinkCard { site: TYPST_CARD.into(), state: ui::CardState::Loading, ..Default::default() });
                todo.push((m.event_id.clone(), src));
            }
        }
        if todo.is_empty() {
            return;
        }
        let (c, key) = (self.clone(), key.clone());
        self.spawn(async move {
            static QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            for (id, src) in todo {
                let got = {
                    let _turn = QUEUE.lock().await;
                    typeset::render_async(src).await
                };
                let card = match got {
                    Ok(img) => {
                        // Card-sized (it's at most 400 px wide there).
                        let px = tokio::task::spawn_blocking(move || {
                            let img = if img.width() > 1000 { image::imageops::resize(&img, 1000, (img.height() as u64 * 1000 / img.width() as u64).max(1) as u32, image::imageops::FilterType::Triangle) } else { img };
                            Pixels::clone_from_slice(img.as_raw(), img.width(), img.height())
                        })
                        .await
                        .ok();
                        ui::LinkCard { site: TYPST_CARD.into(), picture: px, state: ui::CardState::Ready, ..Default::default() }
                    }
                    Err(e) => ui::LinkCard { site: TYPST_CARD.into(), description: e, state: ui::CardState::Ready, ..Default::default() },
                };
                // Turned off meanwhile: not shown.
                if !c.settings.lock().unwrap().typst {
                    return;
                }
                c.st.lock().unwrap().link_cards.insert(id.clone(), card);
                c.update_message(&key, &id);
            }
        });
    }

    /// Link previews for messages with a web link: offered (a tap loads
    /// it) or loaded straight away, as Settings say.
    pub(crate) fn fetch_link_cards(&self, key: &RoomKey, items: &[HistoryItem]) {
        let mode = self.settings.lock().unwrap().link_previews;
        if mode == 0 {
            return;
        }
        let mut load = Vec::new();
        {
            let mut st = self.st.lock().unwrap();
            for m in items {
                if m.media.is_some() || m.notice || st.link_cards.contains_key(&m.event_id) || timeline::is_undecryptable(&m.body) {
                    continue;
                }
                let Some(url) = format::links(&m.body).into_iter().find(|l| ui::LinkCard::wanted(l)) else { continue };
                let state = if mode == 2 { ui::CardState::Loading } else { ui::CardState::Offer };
                st.link_cards.insert(m.event_id.clone(), ui::LinkCard { url: url.clone(), state, ..Default::default() });
                if mode == 2 {
                    load.push((m.event_id.clone(), url));
                }
            }
        }
        for (id, url) in load {
            self.load_link_card(key, id, url);
        }
    }

    /// Fetches one link preview (through the account's proxy).
    pub(crate) fn load_link_card(&self, key: &RoomKey, id: OwnedEventId, url: String) {
        let (c, key) = (self.clone(), key.clone());
        self.spawn(async move {
            let proxy = c.mgr.fetch_proxy(key.0, &url).await;
            let invidious = c.invidious();
            let got = {
                let _slot = PREVIEW_SLOTS.acquire().await;
                whisker_core::link_preview::fetch(&url, proxy.as_deref(), invidious.as_ref()).await
            };
            let card = match got {
                Ok(p) => {
                    let picture = match p.image {
                        Some(b) => tokio::task::spawn_blocking(move || decode(&b, 720, 400, false)).await.ok().flatten(),
                        None => None,
                    };
                    ui::LinkCard { url: p.url, site: p.site, title: p.title, description: p.description, picture, video: p.video, state: ui::CardState::Ready }
                }
                Err(e) => {
                    tracing::debug!("no preview for a link: {e:#}");
                    ui::LinkCard { url, state: ui::CardState::Failed, ..Default::default() }
                }
            };
            c.st.lock().unwrap().link_cards.insert(id.clone(), card);
            c.update_message(&key, &id);
        });
    }

    /// Fetches a GIF or WebP whose still preview stands in for it, a few
    /// times with longer waits, and plays it once it's in.
    pub(crate) fn fetch_animation_later(&self, key: RoomKey, id: OwnedEventId, src: MediaSource) {
        let c = self.clone();
        self.spawn(async move {
            for tries in 0..PREVIEW_TRIES {
                tokio::time::sleep(Duration::from_secs((30 * 2u64.pow(u32::from(tries))).min(300))).await;
                let Some(client) = c.mgr.client(key.0).await else { return };
                let got = {
                    let _slot = PREVIEW_SLOTS.acquire().await;
                    timeline::download_in(&client, &key.1, &src, None).await
                };
                let Ok(b) = got else { continue };
                if let Ok(Some(f)) = tokio::task::spawn_blocking(move || ui::decode_frames(&b, 720, 600)).await {
                    c.st.lock().unwrap().animations.insert(id.clone(), f);
                    c.update_message(&key, &id);
                }
                return;
            }
        });
    }

    /// Forgets a preview that couldn't be loaded and tries again.
    pub(crate) fn retry_picture(&self, key: &RoomKey, m: HistoryItem) {
        {
            let mut st = self.st.lock().unwrap();
            st.pictures.remove(&m.event_id);
            st.picture_tries.remove(&m.event_id);
            st.picture_errors.remove(&m.event_id);
        }
        self.update_message(key, &m.event_id);
        self.fetch_pictures(key, &[m]);
    }

    /// Messages that are only a file's link show that file: asks its
    /// server what it is (once per file), fills that in, and returns
    /// `items` with what's already known filled in.
    pub(crate) fn resolve_links(&self, key: &RoomKey, items: &[HistoryItem]) -> Vec<HistoryItem> {
        let mut out = items.to_vec();
        let (mut ask, mut filled) = (Vec::new(), Vec::new());
        {
            let mut guard = self.st.lock().unwrap();
            let st = &mut *guard;
            for m in &mut out {
                let Some(media) = m.media.as_mut().filter(|x| x.linked) else { continue };
                // Not even asked about when its sender's files are hidden.
                if filters::hides(&m.sender, media) {
                    continue;
                }
                let MediaSource::Plain(mxc) = &media.source else { continue };
                match st.linked.get(mxc) {
                    Some(Some(file)) if media.mime.is_none() => {
                        files::fill(media, file);
                        if let Some(x) = st.messages.get_mut(key).and_then(|l| l.iter_mut().find(|x| x.event_id == m.event_id)) {
                            x.media.clone_from(&m.media);
                        }
                        filled.push(m.event_id.clone());
                    }
                    Some(_) => {}
                    None => {
                        if self.loading.lock().unwrap().insert(mxc.to_string()) {
                            ask.push(mxc.clone());
                        }
                    }
                }
            }
        }
        // Known from before: redraw them as the file they link to.
        for id in &filled {
            self.update_message(key, id);
        }
        if ask.is_empty() {
            return out;
        }
        let (c, key) = (self.clone(), key.clone());
        self.spawn(async move {
            let Some(client) = c.mgr.client(key.0).await else { return };
            for mxc in ask {
                let file = files::probe(&client, &mxc).await.inspect_err(|e| tracing::warn!("couldn't look up {mxc}: {e:#}")).ok();
                c.loading.lock().unwrap().remove(mxc.as_str());
                let filled: Vec<HistoryItem> = {
                    let mut st = c.st.lock().unwrap();
                    st.linked.insert(mxc.clone(), file.clone());
                    let Some(file) = file else { continue };
                    let Some(list) = st.messages.get_mut(&key) else { continue };
                    list.iter_mut()
                        .filter(|m| m.media.as_ref().is_some_and(|x| x.linked && matches!(&x.source, MediaSource::Plain(u) if *u == mxc)))
                        .map(|m| {
                            if let Some(x) = m.media.as_mut() {
                                files::fill(x, &file);
                            }
                            m.clone()
                        })
                        .collect()
                };
                for m in &filled {
                    c.update_message(&key, &m.event_id);
                }
                c.fetch_pictures(&key, &filled);
            }
        });
        out
    }

    // ---- vaults ----
}
