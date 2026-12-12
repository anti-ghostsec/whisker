//! Settings that need more than storing, and voice messages.

use crate::*;

impl Ctl {
    pub(crate) fn set_notify_level(&self, level: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.notify_level = level.clamp(0, 3);
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_notify_level(prefs.notify_level);
        }
    }

    pub(crate) fn remember_volume(&self, level: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.volume = level.clamp(1, 100);
        self.save_settings();
    }

    /// The Invidious server from Settings, when one is set and makes sense.
    pub(crate) fn invidious(&self) -> Option<whisker_core::link_preview::Url> {
        let typed = self.settings.lock().unwrap().invidious.clone();
        (!typed.trim().is_empty()).then(|| whisker_core::link_preview::invidious_base(&typed).ok()).flatten()
    }

    pub(crate) fn set_invidious(&self, typed: String) {
        let typed = typed.trim().to_owned();
        let ok = typed.is_empty() || whisker_core::link_preview::invidious_base(&typed).is_ok();
        {
            let mut prefs = self.settings.lock().unwrap();
            prefs.invidious = typed.clone();
            self.save_settings();
        }
        let here = ok && !typed.is_empty();
        // YouTube cards made the other way are made again the new way.
        self.st.lock().unwrap().link_cards.retain(|_, c| whisker_core::link_preview::Url::parse(&c.url).ok().and_then(|u| whisker_core::link_preview::youtube_id(&u)).is_none());
        self.ui(move |u| u.global::<Prefs>().set_youtube_here(here));
        if !ok {
            self.status("That isn't an Invidious server's address (like yewtu.be, using https).");
        }
    }

    /// Plays the YouTube video a message links to, in the message: fetched
    /// whole through the Invidious server (so YouTube never sees this
    /// device) into the RAM folder, then played like a sent video. Without
    /// a server it opens in the browser.
    pub(crate) async fn play_youtube(&self, key: &RoomKey, m: HistoryItem) {
        let url = self.st.lock().unwrap().link_cards.get(&m.event_id).map(|c| c.url.clone());
        let Some(url) = url else { return };
        let Some(id) = whisker_core::link_preview::Url::parse(&url).ok().and_then(|u| whisker_core::link_preview::youtube_id(&u)) else { return };
        let Some(base) = self.invidious() else {
            self.ui(move |u| u.invoke_open_link(s(url)));
            return;
        };
        let proxy = self.mgr.fetch_proxy(key.0, base.as_str()).await;
        let event = m.event_id.to_string();
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        let here = player::available();
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        let here = false;
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        if here {
            player::stop(&self.ui);
            let id = event.clone();
            self.ui(move |u| {
                let p = u.global::<Player>();
                p.set_id(s(id));
                p.set_loading(true);
            });
        }
        let shown = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let c = self.clone();
        let progress = move |got: u64, total: u64| {
            if total == 0 {
                return;
            }
            let pct = (got.min(total) * 100 / total) as u8;
            if shown.swap(pct, std::sync::atomic::Ordering::Relaxed) != pct {
                c.ui(move |u| u.global::<Player>().set_progress(i32::from(pct)));
            }
        };
        let r = self
            .cancellable(async {
                let bytes = whisker_core::link_preview::youtube_video(&base, &id, proxy.as_deref(), &progress).await?;
                let Some(ext) = timeline::sniff_media(&bytes) else { anyhow::bail!("the server didn't send a video") };
                anyhow::Ok((bytes, ext))
            })
            .await;
        self.ui(|u| u.global::<Player>().set_progress(0));
        match r {
            Ok((bytes, ext)) => self.play_downloaded(event, bytes, ext, here, MediaKind::Video).await,
            Err(e) => {
                #[cfg(any(target_os = "linux", target_os = "android", windows))]
                self.ui(|u| u.global::<Player>().set_loading(false));
                self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't play it: {e:#}") });
            }
        }
    }

    pub(crate) fn set_link_previews(&self, mode: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.link_previews = mode.clamp(0, 2);
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_link_previews(prefs.link_previews);
        }
    }

    pub(crate) fn set_key_sharing(&self, mode: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.key_sharing = mode.clamp(0, 2);
        self.save_settings();
        self.mgr.set_key_sharing(prefs.key_sharing as u8);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_key_sharing(prefs.key_sharing);
        }
    }

    pub(crate) fn set_menu_entry(&self, key: String, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        let (mark, set) = if MENU_OFF_BY_DEFAULT.contains(&key.as_str()) { (format!("+{key}"), on) } else { (key, !on) };
        if set {
            prefs.menu_hidden.insert(mark);
        } else {
            prefs.menu_hidden.remove(&mark);
        }
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            apply_menu(&u, &prefs.menu_hidden);
        }
    }

    /// The vault a new Filters rule goes into: the one of the account
    /// being looked at, else the first vault opened.
    pub(crate) fn rules_vault(&self) -> Option<VaultId> {
        let st = self.st.lock().unwrap();
        st.account.and_then(|a| st.account_vaults.get(&a).cloned()).or_else(|| st.main_vault.clone()).filter(|v| st.vault_rules.contains_key(v))
    }

    /// Each open vault's rules, as changed, saved into it.
    pub(crate) async fn save_vault_rules(&self, changed: Vec<(VaultId, Vec<filters::MediaRule>)>) {
        for (v, rules) in changed {
            if let Err(e) = self.mgr.set_extra(&v, filters::VAULT_KEY, &rules).await {
                self.settings_msg(format!("Couldn't save the filter: {e:#}"));
            }
            self.st.lock().unwrap().vault_rules.insert(v, rules);
        }
        self.vault_rules_changed();
    }

    /// Adds or changes a Filters rule (all kinds off takes it away). It's
    /// kept in the vault of the account being looked at; changing kinds
    /// changes it in every open vault that has it.
    pub(crate) async fn set_media_rule(&self, who: String, pictures: bool, videos: bool, files: bool) {
        let Some(who) = filters::tidy(&who) else {
            self.settings_msg(format!("“{}” isn't a server (x.org) or a person (@name:x.org).", who.trim()));
            return;
        };
        let Some(home) = self.rules_vault() else {
            return self.settings_msg("Unlock a vault first: filters are kept in it.");
        };
        let rule = filters::MediaRule { who: who.clone(), pictures, videos, files };
        let on = pictures || videos || files;
        let changed: Vec<(VaultId, Vec<filters::MediaRule>)> = {
            let st = self.st.lock().unwrap();
            st.vault_rules
                .iter()
                .filter_map(|(v, rules)| {
                    let mut rules = rules.clone();
                    let had = rules.iter().position(|r| r.who == who);
                    match had {
                        Some(i) if on => rules[i] = rule.clone(),
                        Some(i) => drop(rules.remove(i)),
                        None if on && *v == home => rules.push(rule.clone()),
                        None => return None,
                    }
                    Some((v.clone(), rules))
                })
                .collect()
        };
        self.save_vault_rules(changed).await;
    }

    /// Takes a Filters rule away, from every open vault.
    pub(crate) async fn remove_media_rule(&self, who: String) {
        let changed: Vec<(VaultId, Vec<filters::MediaRule>)> = {
            let st = self.st.lock().unwrap();
            st.vault_rules
                .iter()
                .filter(|(_, rules)| rules.iter().any(|r| r.who == who))
                .map(|(v, rules)| (v.clone(), rules.iter().filter(|r| r.who != who).cloned().collect()))
                .collect()
        };
        self.save_vault_rules(changed).await;
    }

    /// The rules of every open vault, in force and listed in Settings.
    pub(crate) fn vault_rules_changed(&self) {
        let rules = filters::merged(self.st.lock().unwrap().vault_rules.values());
        self.rules_changed(rules);
    }

    pub(crate) fn rules_changed(&self, rules: Vec<filters::MediaRule>) {
        filters::set_rules(&rules);
        self.ui(move |u| apply_rules(u, &rules));
        // The open chat and its files list follow at once (a picture let
        // through again loads then).
        let c = self.clone();
        self.spawn(async move {
            c.show_messages().await;
            c.show_thread().await;
            c.show_files_list(false);
            if let Some(key) = c.current_room().await.map(|(k, _)| k) {
                let items = c.st.lock().unwrap().messages.get(&key).cloned().unwrap_or_default();
                c.fetch_pictures(&key, &items);
            }
        });
    }

    /// The people each account blocked (Matrix's ignore list), for
    /// Settings → Filters.
    pub(crate) async fn load_blocked(&self) {
        let mut rows = Vec::new();
        for a in self.mgr.accounts().await.into_iter().filter(|a| a.kind == AccountKind::Human) {
            let Some(client) = self.mgr.client(a.id).await else { continue };
            let mut users = client.subscribe_to_ignore_user_list_changes().get();
            users.sort();
            let name = if a.display_name.is_empty() { a.user_id.clone() } else { a.display_name.clone() };
            rows.extend(users.into_iter().map(|u| (a.id.to_string(), name.clone(), u)));
        }
        self.ui(move |u| {
            let f = u.global::<Filters>();
            let rows: Vec<BlockedRow> = rows.iter().map(|(id, name, user)| BlockedRow { account: s(id), account_name: s(name), user: s(user) }).collect();
            f.set_blocked(ModelRc::new(VecModel::from(rows)));
            f.set_blocked_loaded(true);
        });
    }

    pub(crate) async fn unblock(&self, account: String, user: String) {
        let (Ok(account), Ok(user)) = (account.parse::<AccountId>(), OwnedUserId::try_from(user)) else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        match client.account().unignore_user(&user).await {
            Ok(()) => self.settings_msg(format!("Unblocked {user}. Their messages come back as the server sends them again.")),
            Err(e) => self.settings_msg(format!("Couldn't unblock {user}: {e}")),
        }
        self.load_blocked().await;
    }

    pub(crate) fn set_clear_command(&self, cmd: String) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.clear_command = cmd.trim().to_owned();
        self.save_settings();
    }

    pub(crate) async fn clear_messages(&self, n: i32) {
        let Some((key, room)) = self.current_room().await else { return };
        // Bookmarked messages stay: they go only when deleted one by one.
        let keep: HashSet<String> = self.bookmarks_of(key.0).into_iter().filter(|b| !b.removed && b.room == key.1.as_str()).map(|b| b.event).collect();
        // Decided here, not by what the dialog said: only your own unless
        // the room lets you delete other people's.
        let own = match clear_rights(&room).await {
            (true, _) => None,
            (false, true) => room.client().user_id().map(ToOwned::to_owned),
            _ => {
                self.status("This room doesn't let you delete messages.");
                return;
            }
        };
        let what = if own.is_some() { "your messages" } else { "messages" };
        let of = if own.is_some() { "of your messages" } else { "messages" };
        self.status(format!("Clearing {what}…"));
        let me = self.clone();
        let limit = usize::try_from(n).ok().filter(|n| *n > 0);
        match timeline::clear_room(&room, limit, own.as_deref(), &keep, move |done| me.status(format!("Clearing {what}… {done} deleted"))).await {
            Ok((done, 0)) => self.status(format!("Deleted {done} {of}.")),
            Ok((done, failed)) => self.status(format!("Deleted {done} {of}; {failed} couldn't be deleted.")),
            Err(e) => self.status(format!("Couldn't clear messages: {e:#}")),
        }
    }

    /// A new media cache limit (MB), for open accounts too.
    pub(crate) fn set_media_cache(&self, mb: i32) {
        let mb = mb.clamp(20, 4000);
        {
            let mut prefs = self.settings.lock().unwrap();
            prefs.media_cache_mb = mb;
            self.save_settings();
        }
        self.mgr.set_media_cache_limit(mb as u64 * 1024 * 1024);
        self.ui(move |u| u.global::<Prefs>().set_media_cache_mb(mb));
        let c = self.clone();
        self.spawn(async move {
            c.mgr.apply_media_cache_limit().await;
            c.show_media_cache_used().await;
        });
    }

    /// Shows how much the media caches hold now, on the Settings page.
    pub(crate) async fn show_media_cache_used(&self) {
        let used = self.mgr.media_cache_used().await;
        let text = if used >= 1024 * 1024 { format!("{} MB", used / (1024 * 1024)) } else { format!("{} KB", used / 1024) };
        self.ui(move |u| u.global::<Prefs>().set_media_cache_used(s(text)));
    }

    /// One upload setting changed (`key` as the Settings page names it).
    pub(crate) fn set_upload(&self, key: &str, v: i32) {
        use whisker_core::upload::{Convert, ThumbFormat};
        // Not upload settings, but they come the same way.
        match key {
            "media-cache-mb" => return self.set_media_cache(v),
            "media-in-vault" => {
                let on = v != 0;
                {
                    let mut prefs = self.settings.lock().unwrap();
                    prefs.media_in_vault = on;
                    self.save_settings();
                }
                self.mgr.set_media_in_vault(on);
                self.ui(move |u| u.global::<Prefs>().set_media_in_vault(on));
                // Off: the copy already in the vault goes now.
                if !on {
                    let mgr = self.mgr.clone();
                    return self.spawn(async move {
                        for v in mgr.open_vaults().await {
                            let _ = mgr.persist(&v).await;
                        }
                    });
                }
                return;
            }
            "media-cache-clear" => {
                let c = self.clone();
                self.ui(|u| u.global::<Prefs>().set_media_cache_used(s("clearing…")));
                return self.spawn(async move {
                    c.mgr.clear_media_cache().await;
                    c.show_media_cache_used().await;
                });
            }
            _ => {}
        }
        let mut prefs = self.settings.lock().unwrap();
        let u = &mut prefs.upload;
        let on = v != 0;
        match key {
            "strip" => u.strip_metadata = on,
            "hash" => u.hash_names = on,
            "convert" => {
                u.convert = [Convert::Keep, Convert::Jpeg, Convert::Png]
                    .get(v as usize)
                    .copied()
                    .unwrap_or_default()
            }
            "quality" => u.quality = v.clamp(1, 100) as u8,
            "thumbs" => u.thumbnails = on,
            "thumb-format" => {
                u.thumb_format = if v == 1 {
                    ThumbFormat::Png
                } else {
                    ThumbFormat::Jpeg
                }
            }
            "thumb-quality" => u.thumb_quality = v.clamp(1, 100) as u8,
            "encrypt" => u.always_encrypt = on,
            _ => return,
        }
        self.save_settings();
        let u = prefs.upload.clone();
        drop(prefs);
        self.ui(move |ui| show_upload_prefs(&ui.global::<Prefs>(), &u));
    }

    pub(crate) fn set_ask_room_servers(&self, on: bool) {
        self.change(|p| p.ask_room_servers = on);
    }

    pub(crate) fn set_ask_file_servers(&self, on: bool) {
        self.change(|p| p.ask_file_servers = on);
    }

    pub(crate) fn set_security_notes(&self, on: bool) {
        self.change(|p| p.security_notes = on);
    }

    pub(crate) fn set_link_posters(&self, on: bool) {
        self.change(|p| p.link_posters = on);
    }

    /// Settings → Writing: light fixes ("fix") or unified wording ("unify").
    pub(crate) fn set_writing(&self, which: &str, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        match which {
            "fix" => prefs.light_fixes = on,
            "unify" => prefs.unify_writing = on,
            _ => return,
        }
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            match which {
                "fix" => u.global::<Prefs>().set_light_fixes(on),
                _ => u.global::<Prefs>().set_unify_writing(on),
            }
        }
    }

    pub(crate) fn set_spell_check(&self, on: bool) {
        self.change(|p| p.spell_check = on);
    }

    /// Keeps a word added to the dictionary, in the open account's vault.
    pub(crate) async fn save_spell_word(&self, word: String) {
        let vault = match self.current() {
            Some(key) => self.vault_of(key.0).await,
            None => None,
        }
        .or_else(|| self.st.lock().unwrap().active_vault.clone());
        let Some(vault) = vault else { return };
        let mut words: Vec<String> = self
            .mgr
            .extra(&vault, spell::VAULT_KEY)
            .await
            .unwrap_or_default();
        let word = word.to_lowercase();
        if !words.contains(&word) {
            words.push(word);
            words.sort();
            if let Err(e) = self.mgr.set_extra(&vault, spell::VAULT_KEY, &words).await {
                self.status(format!("Couldn't save the word: {e:#}"));
            }
        }
    }

    pub(crate) fn set_large_videos(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.large_videos = on;
        self.save_settings();
        drop(prefs);
        ui::LARGE_VIDEOS.store(on, std::sync::atomic::Ordering::Relaxed);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_large_videos(on);
        }
        // The videos in the open chat take their new size now.
        let c = self.clone();
        self.spawn(async move {
            c.show_messages().await;
            c.show_thread().await;
        });
    }

    pub(crate) fn set_voice_calls(&self, on: bool) {
        self.change(|p| p.voice_calls = on);
        // Turned off in the middle of a call: it's hung up.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if !on {
            let c = self.clone();
            self.spawn(async move { c.call_hangup().await });
        }
    }

    pub(crate) fn set_change_voice(&self, on: bool) {
        self.change(|p| p.change_voice = on);
    }

    pub(crate) fn set_voice_messages(&self, on: bool) {
        self.change(|p| p.voice_messages = on);
    }

    // ---- voice messages ----

    /// Starts recording a voice message (asking for the microphone first on
    /// phones), and keeps the recording bar's time and bars moving.
    pub(crate) fn voice_start(&self) {
        let c = self.clone();
        std::thread::spawn(move || match voice::start() {
            Ok(()) => {
                c.ui(|u| {
                    u.set_record_time(s("0:00"));
                    u.set_recording(true);
                });
                while voice::recording() {
                    if let Some((t, levels)) = voice::progress(40) {
                        let secs = t.as_secs().min(voice::MAX_LENGTH.as_secs());
                        let time = format!("{}:{:02}", secs / 60, secs % 60);
                        c.ui(move |u| {
                            u.set_record_time(s(time));
                            u.set_record_levels(ModelRc::new(VecModel::from(levels)));
                        });
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => c.status(e),
        });
    }

    pub(crate) fn voice_cancel(&self) {
        self.ui(|u| u.set_recording(false));
        std::thread::spawn(voice::cancel);
    }

    /// Stops the recording and sends it to the room that's open.
    pub(crate) fn voice_send(&self) {
        self.ui(|u| u.set_recording(false));
        let c = self.clone();
        self.spawn(async move {
            let Some((_, room)) = c.current_room().await else {
                voice::cancel();
                return;
            };
            match tokio::task::spawn_blocking(voice::finish).await {
                Ok(Ok(r)) => {
                    c.status("Sending the voice message…");
                    let opts = c.settings.lock().unwrap().upload.clone();
                    match timeline::send_voice(&room, r.data, r.mime, r.ext, r.duration, r.waveform, &opts).await {
                        Ok(()) => c.status(""),
                        Err(e) => c.status(format!("Couldn't send the voice message: {e:#}")),
                    }
                }
                Ok(Err(e)) => c.status(e),
                Err(_) => {}
            }
        });
    }

    pub(crate) fn set_send_reads(&self, on: bool) {
        self.change(|p| p.send_reads = on);
    }

    pub(crate) fn set_send_typing(&self, on: bool) {
        self.change(|p| p.send_typing = on);
    }
}
