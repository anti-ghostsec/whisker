//! Profile edits, devices and verification.

use crate::*;

impl Ctl {
    pub(crate) async fn profile_edit(&self, action: String, id: String, value: String) {
        // The account's writing style (kept in its vault, not on the server).
        if action == "writing" {
            let (what, v) = value.split_once('\n').unwrap_or((&value, ""));
            return self.set_account_writing(id, what.to_owned(), v.to_owned()).await;
        }
        let Ok(aid) = id.parse::<AccountId>() else { return };
        let Some(client) = self.mgr.client(aid).await else { return };
        let r = match action.as_str() {
            "make-ai" | "make-human" => {
                let ai = action == "make-ai";
                if !ai && let Some(h) = self.st.lock().unwrap().agents.remove(&aid) {
                    h.abort();
                }
                match self.mgr.set_kind(aid, if ai { AccountKind::Agent } else { AccountKind::Human }).await {
                    Ok(()) if ai => {
                        self.mgr.vouch_own().await;
                        self.open_settings(format!("ai:{aid}")).await;
                        self.settings_msg("Now pick the AI's API and model, then turn it on.");
                    }
                    Ok(()) => {
                        self.open_settings(format!("account:{aid}")).await;
                        self.settings_msg("This account is a normal account again.");
                    }
                    Err(e) => self.settings_msg(format!("{e:#}")),
                }
                return;
            }
            "move-vault" => {
                let Some((to, name)) = value.parse::<usize>().ok().and_then(|i| self.vault_list_now(i)) else { return };
                let from = self.mgr.accounts().await.into_iter().find(|a| a.id == aid);
                match self.mgr.move_to_vault(aid, &to).await {
                    Ok(()) => {
                        if let Some(a) = from {
                            self.move_kept(&a.user_id, &a.vault, &to).await;
                        }
                        self.note_account_vaults().await;
                        self.sticker_vault_changed(false);
                        self.refresh_accounts().await;
                        self.open_settings(format!("account:{aid}")).await;
                        self.settings_msg(if name == "Main vault" { "Moved to your main vault.".to_owned() } else { format!("Moved to {name}. It now only shows while that vault is unlocked.") });
                    }
                    Err(e) => {
                        self.open_settings(format!("account:{aid}")).await;
                        self.settings_msg(format!("Couldn't move it: {e:#}"));
                    }
                }
                return;
            }
            "rename-device" | "remove-device" => {
                let Some((device, v)) = value.split_once('\n') else { return };
                let rename = action == "rename-device";
                self.ui(move |u| u.set_devices_status(s(if rename { "Renaming…" } else { "Removing…" })));
                let r = if rename { whisker_core::devices::rename(&client, device, v).await } else { whisker_core::devices::remove(&client, device, v).await };
                self.load_devices(aid);
                match r {
                    Ok(()) => self.settings_msg(if rename { "Session renamed." } else { "Session signed out." }),
                    Err(e) if rename => self.settings_msg(format!("Couldn't rename the session: {e:#}")),
                    Err(e) => self.settings_msg(format!("Couldn't remove the session (is the password right?): {e:#}")),
                }
                return;
            }
            "name" => whisker_core::rooms::set_display_name(&client, &value).await,
            "remove-avatar" => whisker_core::rooms::set_avatar(&client, None).await,
            "export-keys" => {
                if value.chars().count() < 8 {
                    return self.settings_msg("Use a passphrase of at least 8 characters; you'll need it to import the file.");
                }
                let Some(path) = save_file_as("Export room keys", "whisker-keys.txt".into()).await else {
                    #[cfg(target_os = "android")]
                    self.settings_msg("Couldn't export keys: Whisker's own folder can't be written to.");
                    return;
                };
                self.settings_msg("Exporting keys…");
                let r = match client.encryption().export_room_keys(path.clone(), &value, |_| true).await {
                    Ok(()) => {
                        whisker_core::vault::owner_only(&path, false);
                        finish_save(&path, "text/plain").await
                    }
                    Err(e) => Err(format!("{e:#}")),
                };
                self.settings_msg(match r {
                    Ok(shown) => format!("Keys exported to {shown}. Keep the file and its passphrase safe: together they unlock your messages."),
                    Err(e) => format!("Couldn't export keys: {e}"),
                });
                return;
            }
            "import-keys" => {
                if value.is_empty() {
                    return self.settings_msg("Enter the passphrase the key file was exported with.");
                }
                let Some(path) = pick_path("Import room keys").await else {
                    return;
                };
                self.settings_msg("Importing keys…");
                // Picked from another app (only in memory): the import reads a
                // file, so it gets a copy in a private scratch folder (in
                // memory on Linux) for that long, wiped after.
                let scratch = whisker_core::stores::scratch();
                let path = match (whisker_core::memfiles::get(&path), &scratch) {
                    (Some(d), Some(sc)) => match sc.write("keys.txt", &d) {
                        Ok(p) => p,
                        Err(e) => return self.settings_msg(format!("Couldn't read the key file: {e}")),
                    },
                    (Some(_), None) => return self.settings_msg("Couldn't read the key file: no private folder for it"),
                    (None, _) => path,
                };
                let r = client.encryption().import_room_keys(path, &value).await;
                drop(scratch);
                self.settings_msg(match r {
                    Ok(r) => format!("Imported {} of {} keys. Older encrypted messages will show when you reopen a room.", r.imported_count, r.total_count),
                    Err(e) => format!("Couldn't import keys (is the passphrase right?): {e}"),
                });
                let mut st = self.st.lock().unwrap();
                st.messages.retain(|(a, _), _| *a != aid);
                st.older.retain(|(a, _), _| *a != aid);
                return;
            }
            "secure" | "reset-identity" => {
                use whisker_core::verify;
                self.settings_msg("Setting up verification…");
                let r = if action == "secure" {
                    verify::ensure_identity(&client, Some(&value)).await.and_then(|ok| if ok { Ok(()) } else { Err(anyhow::anyhow!("the server wants your password")) })
                } else {
                    verify::reset_identity(&client, &value).await
                };
                if let Err(e) = r {
                    return self.settings_msg(format!("Couldn't set up verification (is the password right?): {e:#}"));
                }
                self.mgr.vouch_own().await;
                // A recovery key straight away, so the next login can verify itself.
                let key = verify::enable_recovery(&client).await;
                self.open_settings(format!("account:{aid}")).await;
                match key {
                    Ok(k) => {
                        self.show_recovery_key(k);
                        self.settings_msg("This session is verified.");
                    }
                    Err(e) => self.settings_msg(format!("This session is verified, but the recovery key couldn't be made: {e:#}")),
                }
                return;
            }
            "make-recovery" => {
                self.settings_msg("Making a recovery key and backing up your keys…");
                let key = whisker_core::verify::enable_recovery(&client).await;
                self.open_settings(format!("account:{aid}")).await;
                match key {
                    Ok(k) => self.show_recovery_key(k),
                    Err(e) => self.settings_msg(format!("Couldn't make a recovery key: {e:#}")),
                }
                return;
            }
            "new-recovery" => {
                self.settings_msg("Making a new recovery key…");
                let key = whisker_core::verify::new_recovery_key(&client).await;
                self.open_settings(format!("account:{aid}")).await;
                match key {
                    Ok(k) => self.show_recovery_key(Some(k)),
                    Err(e) => self.settings_msg(format!("Couldn't make a new recovery key: {e:#}")),
                }
                return;
            }
            "verify-self" => {
                let Some(me) = client.user_id().map(ToOwned::to_owned) else { return };
                self.ui(|u| {
                    u.set_verify_self(true);
                    u.set_verify_state(s("waiting"));
                    u.set_verify_message(s(""));
                    u.set_verify_open(true);
                });
                if let Err(e) = whisker_core::verify::start(&client, &self.mgr.event_sender(), aid, &me).await {
                    let m = format!("{e:#}");
                    self.ui(move |u| {
                        u.set_verify_state(s("cancelled"));
                        u.set_verify_message(s(m));
                    });
                }
                return;
            }
            "avatar" => {
                let Some(path) = pick_paths("Choose a profile picture", IMAGE_EXTS, false).await.into_iter().next() else { return };
                self.settings_msg("Uploading picture…");
                whisker_core::rooms::set_avatar(&client, Some(&path)).await
            }
            _ => return,
        };
        match r {
            Ok(()) => {
                self.mgr.refresh_profile(aid).await;
                self.open_settings(format!("account:{aid}")).await;
                self.settings_msg("Profile updated.");
            }
            Err(e) => self.settings_msg(format!("Couldn't update your profile: {e:#}")),
        }
    }

    /// Lists `aid`'s sessions on its account page (asks the server, so it
    /// fills in after the page opens).
    pub(crate) fn load_devices(&self, aid: AccountId) {
        self.ui(|u| {
            u.set_devices(ModelRc::default());
            u.set_devices_status(s("Loading sessions…"));
        });
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(aid).await else { return };
            let r = whisker_core::devices::list(&client).await;
            c.ui(move |u| {
                // The page moved on to another account meanwhile.
                if u.get_account_form().id != aid.to_string().as_str() {
                    return;
                }
                match r {
                    Ok(list) => {
                        let rows: Vec<DeviceRow> = list
                            .iter()
                            .map(|d| DeviceRow {
                                id: s(&d.id),
                                name: s(&d.name),
                                seen: s(d.last_seen.and_then(|ms| UInt::new(ms)).map(|ms| seen_label(MilliSecondsSinceUnixEpoch(ms))).unwrap_or_default()),
                                current: d.current,
                            })
                            .collect();
                        u.set_devices(ModelRc::new(VecModel::from(rows)));
                        u.set_devices_status(s(""));
                    }
                    Err(e) => u.set_devices_status(s(format!("Couldn't load the sessions: {e:#}"))),
                }
            });
        });
    }

    /// Shows a just-made recovery key on the account page.
    pub(crate) fn show_recovery_key(&self, key: Option<String>) {
        let Some(key) = key else { return };
        self.ui(move |u| {
            let mut f = u.get_account_form();
            f.recovery_key = s(&key);
            f.recovery_on = true;
            u.set_account_form(f);
        });
    }

    pub(crate) async fn verify_action(&self, action: String) {
        let current = self.st.lock().unwrap().verifying.clone();
        if action == "close" {
            self.st.lock().unwrap().verifying = None;
            self.ui(|u| u.set_verify_open(false));
            // The verified badge may have changed.
            if let Some((_, user, _)) = current
                && let Some(key) = self.current()
            {
                self.open_profile(&key, user).await;
            }
            return;
        }
        let Some((account, user, flow)) = current else {
            return self.ui(|u| u.set_verify_open(false));
        };
        let Some(client) = self.mgr.client(account).await else { return };
        let tx = self.mgr.event_sender();
        let r = match action.as_str() {
            "accept" => whisker_core::verify::accept(&client, &tx, account, &user, &flow).await,
            "match" => whisker_core::verify::confirm(&client, &user, &flow, true).await,
            "mismatch" => whisker_core::verify::confirm(&client, &user, &flow, false).await,
            "cancel" => {
                let r = whisker_core::verify::cancel(&client, &user, &flow).await;
                self.st.lock().unwrap().verifying = None;
                self.ui(|u| u.set_verify_open(false));
                r
            }
            _ => Ok(()),
        };
        if let Err(e) = r {
            let m = format!("{e:#}");
            self.ui(move |u| {
                u.set_verify_state(s("cancelled"));
                u.set_verify_message(s(m));
            });
        }
    }

    pub(crate) async fn on_verification(&self, account: AccountId, user: OwnedUserId, flow: String, state: whisker_core::verify::VerifyState) {
        use whisker_core::verify::VerifyState as V;
        {
            let mut st = self.st.lock().unwrap();
            // One verification at a time; others time out on their own.
            if st.verifying.as_ref().is_some_and(|(a, u, f)| (*a, u, f) != (account, &user, &flow)) {
                return;
            }
            st.verifying = Some((account, user.clone(), flow.clone()));
        }
        let name = match self.mgr.client(account).await {
            Some(c) => match c.account().fetch_user_profile_of(&user).await {
                Ok(p) => p.get_static::<matrix_sdk::ruma::profile::DisplayName>().ok().flatten().unwrap_or_else(|| user.localpart().to_owned()),
                Err(_) => user.localpart().to_owned(),
            },
            None => user.localpart().to_owned(),
        };
        let is_self = self.mgr.client(account).await.and_then(|c| c.user_id().map(|u| u == user)).unwrap_or(false);
        let (tag, emojis, msg) = match state {
            V::Incoming { .. } => ("incoming", vec![], String::new()),
            V::Waiting => ("waiting", vec![], String::new()),
            V::Emojis(e) => ("emojis", e, String::new()),
            V::Confirmed => ("confirmed", vec![], String::new()),
            V::Done => ("done", vec![], String::new()),
            V::Cancelled(m) => ("cancelled", vec![], m),
        };
        if tag == "done" {
            // Look them up again: they're verified now.
            self.st.lock().unwrap().trust.retain(|(a, u), _| (*a, u) != (account, &user));
            if is_self {
                let me = self.clone();
                self.spawn(async move { me.watch_own_verified(account).await });
            }
        }
        if matches!(tag, "done" | "cancelled") {
            // Keep the screen, but stop tracking so new requests can come in.
            self.st.lock().unwrap().verifying = None;
        }
        self.ui(move |u| {
            let items: Vec<EmojiItem> = emojis.iter().map(|(sym, n)| EmojiItem { symbol: s(sym), name: s(n) }).collect();
            u.set_verify_emojis(ModelRc::new(VecModel::from(items)));
            u.set_verify_name(s(&name));
            u.set_verify_self(is_self);
            u.set_verify_state(s(tag));
            u.set_verify_message(s(msg));
            u.set_verify_open(true);
        });
    }

    /// After verifying this login with another: the other session's
    /// signature on it comes a moment later (through a keys query), so the
    /// account page's "This session isn't verified yet" is checked again
    /// for a while and turned to verified as soon as it is, without having
    /// to leave the page and come back.
    pub(crate) async fn watch_own_verified(&self, account: AccountId) {
        let Some(client) = self.mgr.client(account).await else { return };
        for _ in 0..30 {
            let verified = whisker_core::verify::own_session(&client).await == 2;
            if verified {
                // Others may have passed this device over while it wasn't
                // verified: its post-quantum key is said again for them.
                let c = client.clone();
                self.spawn(async move { whisker_core::secure::announce_again(&c).await });
                let id = account.to_string();
                self.ui(move |u| {
                    if u.get_current_account().as_str() == id {
                        u.set_current_device_unverified(false);
                    }
                    let mut f = u.get_account_form();
                    if f.id.as_str() == id && f.session_verified != 2 {
                        f.session_verified = 2;
                        u.set_account_form(f);
                    }
                });
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    /// Goes to a pinned message (from the list in Room info).
    pub(crate) async fn go_to_pinned(&self, id: String) {
        let Ok(target) = OwnedEventId::try_from(id) else { return };
        let Some((key, room)) = self.current_room().await else { return };
        self.jump_to(&key, &room, target).await;
    }

    pub(crate) async fn profile_requested(&self, user: String) {
        let Ok(user) = OwnedUserId::try_from(user) else { return };
        let Some(key) = self.current() else { return };
        self.open_profile(&key, user).await;
    }
}
