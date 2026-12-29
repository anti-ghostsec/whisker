//! Unlocking, hidden vaults and locking.

use crate::*;

impl Ctl {
    pub(crate) async fn unlock(&self, pass: String) {
        self.ui(|u| {
            u.set_busy(true);
            u.set_error(s(""));
        });
        let pass = match self.with_keyfiles("unlock", &pass) {
            Ok(p) => p,
            Err(e) => {
                return self.ui(move |u| {
                    u.set_busy(false);
                    u.set_error(s(e));
                });
            }
        };
        let res = if self.mgr.is_empty() { self.mgr.create_vault(&pass).await.map(|v| vec![v]) } else { self.mgr.unlock(&pass).await };
        match res {
            Ok(v) if v.is_empty() => self.ui(|u| {
                u.set_busy(false);
                u.set_error(s("No vault opens with that passphrase."));
            }),
            Ok(vaults) => {
                self.ui(|u| {
                    u.set_busy(false);
                    u.set_first_run(false);
                    u.set_screen(1);
                });
                self.after_unlock(vaults).await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| {
                    u.set_busy(false);
                    u.set_error(s(m));
                });
            }
        }
    }

    pub(crate) async fn after_unlock(&self, vaults: Vec<VaultId>) {
        // Looking for a newer Whisker, once a day while it runs (when
        // that's on). Started once the first vault is open: it goes through
        // an account's proxy when one has one, which only shows then.
        {
            static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let c = self.clone();
                self.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    loop {
                        if c.settings.lock().unwrap().auto_update {
                            c.look_for_update(false).await;
                        }
                        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
                    }
                });
            }
        }
        {
            let mut st = self.st.lock().unwrap();
            if st.main_vault.is_none() {
                st.main_vault = vaults.first().cloned();
            }
        }
        let mut handles = Vec::new();
        for v in &vaults {
            if let Some(words) = self.mgr.extra::<Vec<String>>(v, spell::VAULT_KEY).await {
                spell::add_custom(words);
            }
            let own: String = self.mgr.extra(v, writing::WORDS_KEY).await.unwrap_or_default();
            self.st.lock().unwrap().own_words.insert(v.clone(), own);
            let mut rules: Vec<filters::MediaRule> = self.mgr.extra(v, filters::VAULT_KEY).await.unwrap_or_default();
            // Rules older versions kept in settings.json go into the first
            // vault opened, and out of that file.
            let legacy = std::mem::take(&mut self.settings.lock().unwrap().media_rules);
            if !legacy.is_empty() {
                rules = filters::merged([&rules, &legacy]);
                match self.mgr.set_extra(v, filters::VAULT_KEY, &rules).await {
                    Ok(()) => {
                        self.save_settings();
                    }
                    Err(e) => {
                        tracing::warn!("couldn't move the Filters rules into the vault: {e:#}");
                        self.settings.lock().unwrap().media_rules = legacy;
                    }
                }
            }
            self.st.lock().unwrap().vault_rules.insert(v.clone(), rules);
            let kept = self.mgr.extra::<Vec<Sticker>>(v, stickers::VAULT_KEY).await.unwrap_or_default();
            let emoji = self.mgr.extra::<Vec<Sticker>>(v, stickers::EMOJI_KEY).await.unwrap_or_default();
            self.st.lock().unwrap().vault_stickers.insert(v.clone(), (kept, emoji));
            let me = self.clone();
            whisker_agent::set_styler(std::sync::Arc::new(move |account, text, keep| me.written_keeping(Some(account), text, keep)));
            handles.extend(whisker_agent::start_vault(&self.mgr, v).await);
        }
        self.note_account_vaults().await;
        self.sticker_vault_changed(true);
        self.vault_rules_changed();
        {
            let mut st = self.st.lock().unwrap();
            for (account, h) in handles {
                if let Some(old) = st.agents.insert(account, h) {
                    old.abort();
                }
            }
            st.last_activity = Some(Instant::now());
            if let Some(v) = vaults.last() {
                st.active_vault = Some(v.clone());
            }
        }
        self.refresh_accounts().await;
        self.show_hidden_count().await;
        let waiting = !self.st.lock().unwrap().sharing.is_empty();
        if waiting {
            self.open_share().await;
        }
    }

    /// The open vaults, the one unlocked at the start first, with their
    /// names as shown ("Main vault", "Hidden vault 1"…).
    pub(crate) async fn vault_list(&self) -> Vec<(VaultId, String)> {
        let mut open = self.mgr.open_vaults().await;
        open.sort();
        let main = self.st.lock().unwrap().main_vault.clone();
        if let Some(m) = &main
            && let Some(i) = open.iter().position(|v| v == m)
        {
            let m = open.remove(i);
            open.insert(0, m);
        }
        let mut n = 0;
        let list: Vec<(VaultId, String)> = open
            .into_iter()
            .map(|v| {
                if Some(&v) == main.as_ref() {
                    (v, "Main vault".to_owned())
                } else {
                    n += 1;
                    (v, format!("Hidden vault {n}"))
                }
            })
            .collect();
        self.st.lock().unwrap().vault_names = list.clone();
        list
    }

    /// The `i`th vault as last shown by [`Self::vault_list`].
    pub(crate) fn vault_list_now(&self, i: usize) -> Option<(VaultId, String)> {
        self.st.lock().unwrap().vault_names.get(i).cloned()
    }

    /// Draws the settings page that's open again (an account's page then
    /// offers the vaults open now).
    pub(crate) async fn reopen_settings(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let _ = tx.send(ui.upgrade().map(|u| u.get_nav_selected().to_string()));
        });
        if let Ok(Some(id)) = rx.await {
            self.open_settings(id).await;
        }
    }

    /// Says in settings how many hidden vaults are open.
    pub(crate) async fn show_hidden_count(&self) {
        let n = self.vault_list().await.iter().filter(|(_, n)| n != "Main vault").count() as i32;
        self.ui(move |u| u.global::<Prefs>().set_hidden_vaults(n));
    }

    /// Locks every vault but the one unlocked at the start: their accounts
    /// stop and vanish, the others keep running.
    pub(crate) async fn lock_hidden(&self) {
        let list = self.vault_list().await;
        let hidden: Vec<VaultId> = list.into_iter().filter(|(_, n)| n != "Main vault").map(|(v, _)| v).collect();
        if hidden.is_empty() {
            return;
        }
        if let Err(e) = self.close_vaults(&hidden, false).await {
            return self.settings_msg(format!("{e:#}"));
        }
        self.settings_msg("Hidden vaults locked. Their accounts are gone until you unlock them again.");
    }

    /// Destroys every vault that isn't open, decoys included: for a hidden
    /// vault whose passphrase is forgotten (see `vault::wipe_except`).
    pub(crate) async fn wipe_unopened(&self) {
        self.settings_msg("Destroying every vault that isn't open…");
        self.settings_msg(match self.mgr.wipe_unopened().await {
            Ok(()) => "Done. Every vault that wasn't open is now random bytes, like the decoys, and nothing opens it again. The vaults that were open are untouched.".to_owned(),
            Err(e) => format!("Couldn't destroy them: {e:#}"),
        });
    }

    /// Deletes the hidden vault `pass` opens (unlocking it first, so its
    /// accounts can be signed out), never the main one.
    pub(crate) async fn delete_hidden(&self, pass: String) {
        let pass = match self.with_keyfiles("hidden", &pass) {
            Ok(p) => p,
            Err(e) => return self.settings_msg(e),
        };
        self.settings_msg("Looking for the vault…");
        let id = match self.mgr.vault_for_passphrase(&pass).await {
            Ok(Some(id)) => id,
            Ok(None) => return self.settings_msg("No vault opens with that passphrase. Nothing was deleted."),
            Err(e) => return self.settings_msg(format!("{e:#}")),
        };
        if self.st.lock().unwrap().main_vault.as_ref() == Some(&id) {
            return self.settings_msg("That's your main vault, which can't be deleted here. Nothing was deleted.");
        }
        if !self.mgr.open_vaults().await.contains(&id) {
            match self.mgr.unlock(&pass).await {
                Ok(v) if v.contains(&id) => {}
                Ok(_) => return self.settings_msg("That vault couldn't be opened. Nothing was deleted."),
                Err(e) => return self.settings_msg(format!("{e:#}")),
            }
        }
        match self.close_vaults(std::slice::from_ref(&id), true).await {
            Ok(()) => self.settings_msg("Hidden vault deleted. Its accounts are signed out here and on their servers, and its file is now random bytes like the decoys, so nothing opens it again."),
            Err(e) => self.settings_msg(format!("Couldn't delete the vault: {e:#}")),
        }
    }

    /// Locks (or with `delete`, deletes) `hidden`: their accounts stop and
    /// vanish, the others keep running.
    pub(crate) async fn close_vaults(&self, hidden: &[VaultId], delete: bool) -> anyhow::Result<()> {
        let hidden = hidden.to_vec();
        let mut gone: HashSet<AccountId> = self.mgr.accounts().await.into_iter().filter(|a| hidden.contains(&a.vault)).map(|a| a.id).collect();
        // Those that never loaded too.
        gone.extend(self.mgr.not_loaded().await.into_iter().filter(|(v, ..)| hidden.contains(v)).map(|(_, id, _)| id));
        // Their AI agents stop first.
        {
            let mut st = self.st.lock().unwrap();
            for id in &gone {
                if let Some(h) = st.agents.remove(id) {
                    h.abort();
                }
            }
        }
        if self.current().is_some_and(|k| gone.contains(&k.0)) {
            let ui = self.ui.clone();
            let _ = tokio::task::spawn_blocking(move || stop_all_media(&ui)).await;
        }
        let mut failed = None;
        for v in &hidden {
            if delete {
                if let Err(e) = self.mgr.delete_vault(v).await {
                    failed = Some(e);
                }
            } else {
                self.mgr.lock_vault(v).await;
            }
        }
        // Nothing of theirs stays in memory or on screen.
        {
            let mut st = self.st.lock().unwrap();
            let theirs = |k: &RoomKey| gone.contains(&k.0);
            st.messages.retain(|k, _| !theirs(k));
            st.older.retain(|k, _| !theirs(k));
            st.older_failed.retain(|k, _| !theirs(k));
            st.reactions.retain(|k, _| !theirs(k));
            st.votes.retain(|k, _| !theirs(k));
            st.space_rooms.retain(|k, _| !theirs(k));
            st.redecrypting.retain(|k| !theirs(k));
            st.notified.retain(|k, _| !theirs(k));
            st.typing.retain(|k, _| !theirs(k));
            st.members_cache.retain(|k, _| !theirs(k));
            st.marks.retain(|k, _| !theirs(k));
            st.marks_pending.retain(|k| !theirs(k));
            st.cleared.retain(|k, _| !theirs(k));
            st.fresh.retain(|k, _| !theirs(k));
            st.trust.retain(|k, _| !gone.contains(&k.0));
            st.synced.retain(|a| !gone.contains(a));
            st.offline.retain(|a| !gone.contains(a));
            st.failed.retain(|a, _| !gone.contains(a));
            st.detected.retain(|a, _| !gone.contains(a));
            st.pending_cards.retain(|a, _| !gone.contains(a));
            st.twin_queue.retain(|(a, b), _| !gone.contains(a) && !gone.contains(b));
            if st.files.as_ref().is_some_and(|f| theirs(&f.key)) {
                st.files = None;
            }
            if st.account.is_some_and(|a| gone.contains(&a)) {
                st.account = None;
                st.room = None;
                st.thread = None;
                st.reply_to = None;
                st.editing = None;
            }
            if st.active_vault.as_ref().is_some_and(|v| hidden.contains(v)) {
                st.active_vault = st.main_vault.clone();
            }
            st.vault_stickers.retain(|v, _| !hidden.contains(v));
            st.vault_rules.retain(|v, _| !hidden.contains(v));
        }
        self.note_account_vaults().await;
        self.sticker_vault_changed(true);
        self.vault_rules_changed();
        self.refresh_accounts().await;
        self.refresh_rooms().await;
        self.show_messages().await;
        self.show_hidden_count().await;
        self.open_settings("general".to_owned()).await;
        failed.map_or(Ok(()), Err)
    }

    pub(crate) async fn unlock_more(&self, pass: String) {
        let pass = match self.with_keyfiles("hidden", &pass) {
            Ok(p) => p,
            Err(e) => return self.settings_msg(e),
        };
        match self.mgr.unlock(&pass).await {
            // Already open (just made, say): that's not "no vault".
            Ok(v) if v.is_empty() && self.mgr.passphrase_in_use(&pass, None).await.unwrap_or(false) => {
                self.settings_msg("That vault is already unlocked. To put an account in it, open the account on the left and pick the vault under Vault.");
            }
            Ok(v) if v.is_empty() => self.settings_msg("No locked vault opens with that passphrase."),
            Ok(v) => {
                self.after_unlock(v).await;
                self.show_hidden_count().await;
                self.reopen_settings().await;
                self.settings_msg("Hidden vault unlocked. New accounts go into it until you lock it, and accounts you have can be moved into it (open one below, then Vault).");
            }
            Err(e) => self.settings_msg(format!("{e:#}")),
        }
    }

    pub(crate) async fn create_hidden(&self, pass: String) {
        let keyed = self.st.lock().unwrap().keyfiles.get("hidden").is_some_and(|k| !k.is_empty());
        if pass.chars().count() < 8 && !keyed {
            return self.settings_msg("Use at least 8 characters (or keyfiles).");
        }
        let pass = match self.with_keyfiles("hidden", &pass) {
            Ok(p) => p,
            Err(e) => return self.settings_msg(e),
        };
        // One passphrase opening two vaults (the main one included, which
        // is open now) would open both: handing it over would give the
        // hidden one away.
        self.settings_msg("Checking the passphrase isn't used already…");
        match self.mgr.passphrase_in_use(&pass, None).await {
            Ok(false) => {}
            Ok(true) => return self.settings_msg("That passphrase already opens one of your vaults. A hidden vault needs a passphrase of its own."),
            Err(e) => return self.settings_msg(format!("{e:#}")),
        }
        match self.mgr.create_vault(&pass).await {
            Ok(v) => {
                self.st.lock().unwrap().active_vault = Some(v);
                self.show_hidden_count().await;
                self.reopen_settings().await;
                self.settings_msg("Hidden vault created. Accounts you add now go into it, and accounts you have can be moved into it (open one below, then Vault).");
            }
            Err(e) => self.settings_msg(format!("{e:#}")),
        }
    }

    pub(crate) async fn lock(&self) {
        // A call going on is hung up first, while the account can still say so.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.call_hangup().await;
        self.locks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // First: sound and the microphone stop at once.
        let ui = self.ui.clone();
        let _ = tokio::task::spawn_blocking(move || stop_all_media(&ui)).await;
        let agents = std::mem::take(&mut self.st.lock().unwrap().agents);
        for a in agents.into_values() {
            a.abort();
        }
        self.mgr.lock_all().await;
        spell::clear_custom();
        // Links to files handed to other apps end, and files picked from
        // them are let go (both only ever in memory).
        #[cfg(target_os = "android")]
        {
            droid::end_handed(true);
            droid::release_all_picked();
            file_apps::forget();
        }
        whisker_core::stores::shred_dir(&media_dir(self.mgr.data_dir()));
        {
            // The tag filter stays as it was (its control still shows it),
            // so the list after unlocking is the filtered one.
            let mut st = self.st.lock().unwrap();
            let tag_filter = st.tag_filter.take();
            *st = State { tag_filter, ..State::default() };
        }
        self.show_keyfiles();
        // Your emoji leave with the vault: from messages and the React menu.
        timeline::set_custom_emoji(Vec::new());
        self.show_quick_reactions();
        self.avatars.lock().unwrap().clear();
        self.ui(|u| {
            ui::with(|m| m.clear());
            u.set_recording(false);
            u.set_screen(0);
            u.set_current_account(s(""));
            u.set_current_room(s(""));
            u.set_current_room_name(s(""));
            u.set_current_account_name(s(""));
            u.set_status(s(""));
            u.set_draft(s(""));
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_pane(1);
            // On a phone an open side panel hides the accounts' pictures.
            u.set_profile_open(false);
            u.set_room_info_open(false);
            u.set_thread_open(false);
            u.set_exploring(false);
            u.set_account_problem(s(""));
            u.set_account_unloaded(false);
            u.set_share_open(false);
            u.set_share_what(s(""));
        });
    }

    // ---- accounts and rooms ----
}
