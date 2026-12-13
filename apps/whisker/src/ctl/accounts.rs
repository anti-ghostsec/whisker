//! Signing in and up, the settings page, AI accounts and keyfiles.

use crate::*;

impl Ctl {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn login(&self, hs: String, user: String, pass: String, tags: String, proxy: String, agent: bool, register: bool, token: String) {
        let Some(vault) = self.st.lock().unwrap().active_vault.clone() else { return };
        let (hs, user) = split_login(&hs, &user);
        // Sign-up steps only the person can do (a captcha, a page on the
        // server's site) are asked for in the dialog.
        let proxied = !proxy.trim().is_empty();
        let me = self.clone();
        let ask = move |step: whisker_core::SignupStep| -> std::pin::Pin<Box<dyn std::future::Future<Output = whisker_core::SignupAnswer> + Send>> {
            let me = me.clone();
            Box::pin(async move { me.ask_signup(step, proxied).await })
        };
        self.ui(|u| {
            u.set_busy(true);
            u.set_login_error(s(""));
        });
        let res = self
            .mgr
            .login(LoginRequest {
                vault: &vault,
                register,
                token: Some(token.trim()).filter(|t| !t.is_empty()),
                homeserver: hs.trim(),
                username: user.trim(),
                password: &pass,
                kind: if agent { AccountKind::Agent } else { AccountKind::Human },
                tags: split_tags(&tags).into_iter().collect::<BTreeSet<_>>(),
                proxy: Some(proxy.trim().to_owned()).filter(|p| !p.is_empty()),
                ask: Some(&ask),
            })
            .await;
        self.st.lock().unwrap().signup = None;
        self.ui(|u| u.set_signup_step(0));
        match res {
            Ok(id) => {
                self.ui(|u| {
                    u.set_busy(false);
                    u.set_show_login(false);
                });
                if agent {
                    self.open_settings(format!("ai:{id}")).await;
                } else {
                    self.st.lock().unwrap().account = Some(id);
                    self.refresh_accounts().await;
                }
            }
            Err(e) => {
                let m = format!("{e:#}");
                // Sentence case for the dialog.
                let m = m.chars().next().map(|c| c.to_uppercase().collect::<String>() + &m[c.len_utf8()..]).unwrap_or(m);
                self.ui(move |u| {
                    u.set_busy(false);
                    u.set_login_error(s(m));
                });
            }
        }
    }

    /// Shows a sign-up step in the dialog and waits for the person's answer.
    pub(crate) async fn ask_signup(&self, step: whisker_core::SignupStep, proxied: bool) -> whisker_core::SignupAnswer {
        use whisker_core::{SignupAnswer, SignupStep};
        let (kind, picture, stage, url, note) = match step {
            SignupStep::Captcha { image, retry } => {
                let Some(px) = tokio::task::spawn_blocking(move || decode(&image, 600, 240, false)).await.ok().flatten() else {
                    return SignupAnswer::Cancel;
                };
                (1, Some(px), String::new(), String::new(), retry.unwrap_or_default())
            }
            SignupStep::Fallback { stage, url, retry } => (2, None, stage, url, retry.unwrap_or_default()),
            // The documents, one a line; their links kept for Copy and Open.
            SignupStep::Terms { documents } => {
                let shown = documents.iter().map(|(name, url)| format!("{name}: {url}")).collect::<Vec<_>>().join("\n");
                let links = documents.into_iter().map(|d| d.1).collect::<Vec<_>>().join("\n");
                (3, None, shown, links, String::new())
            }
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.st.lock().unwrap().signup = Some((tx, url, proxied));
        self.ui(move |u| {
            if let Some(px) = picture {
                u.set_signup_picture(Image::from_rgba8(px));
            }
            u.set_signup_stage(s(stage));
            u.set_signup_note(s(note));
            u.set_signup_step(kind);
        });
        let answer = rx.await.unwrap_or(SignupAnswer::Cancel);
        self.ui(|u| {
            u.set_signup_step(0);
            u.set_signup_note(s(""));
        });
        answer
    }

    /// The dialog's answer to a sign-up step: 0 cancel, 1 the captcha's
    /// answer (`text`), 2 a new picture, 3 done on the server's page (or
    /// the terms agreed to), 4 copy that page's (or the terms') links, 5
    /// open them.
    pub(crate) fn signup_answer(&self, kind: i32, text: String) {
        use whisker_core::SignupAnswer;
        let mut st = self.st.lock().unwrap();
        if matches!(kind, 4 | 5) {
            let Some((_, url, proxied)) = st.signup.as_ref() else { return };
            let (url, proxied) = (url.clone(), *proxied);
            drop(st);
            if kind == 4 || proxied {
                let note = if proxied {
                    "Link copied, not opened: this account uses a proxy and your browser doesn't. Paste it into a browser that uses the same proxy (Tor Browser for Tor)."
                } else {
                    "Copied."
                };
                self.ui(move |u| {
                    u.invoke_copy_text(s(url));
                    u.set_signup_note(s(note));
                });
            } else {
                for link in url.lines() {
                    open_link(link);
                }
            }
            return;
        }
        let Some((tx, ..)) = st.signup.take() else { return };
        let _ = tx.send(match kind {
            1 => SignupAnswer::Text(text),
            2 => SignupAnswer::NewPicture,
            3 => SignupAnswer::Done,
            _ => SignupAnswer::Cancel,
        });
    }

    // ---- settings ----

    pub(crate) fn set_theme(&self, i: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.theme = Theme::from_index(i);
        self.save_settings();
    }

    pub(crate) fn set_auto_lock(&self, i: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.auto_lock_minutes = AUTO_LOCK_MINUTES.get(i as usize).copied().unwrap_or(0);
        self.save_settings();
    }

    /// Shows settings at page `id` ("general", "account:<id>", "ai:<id>").
    /// Settings → Spelling shows the open vault's own word list.
    pub(crate) async fn show_own_words(&self) {
        let Some(v) = self.spell_vault().await else { return };
        let text = self.st.lock().unwrap().own_words.get(&v).cloned().unwrap_or_default();
        self.ui(move |u| u.global::<Prefs>().set_writing_words(s(text)));
    }

    /// Its Save button.
    pub(crate) async fn save_own_words(&self, text: String) {
        let Some(v) = self.spell_vault().await else {
            return self.settings_msg("Unlock an account first.");
        };
        match self.mgr.set_extra(&v, writing::WORDS_KEY, &text).await {
            Ok(()) => {
                self.st.lock().unwrap().own_words.insert(v, text);
                self.settings_msg("Saved your words.");
            }
            Err(e) => self.settings_msg(format!("Couldn't save your words: {e:#}")),
        }
    }

    pub(crate) async fn open_settings(&self, id: String) {
        self.show_own_words().await;
        let id = if id.is_empty() { "general".to_owned() } else { id };
        let accounts = self.mgr.accounts().await;
        // (id, title, subtitle, section, robot, avatar): plain data, Slint structs are built on the UI thread.
        type NavData = (String, String, String, &'static str, bool, Option<OwnedMxcUri>);
        let mut nav: Vec<NavData> = vec![("general".into(), "General".into(), String::new(), "", false, None)];
        for (kind, prefix, section) in [(AccountKind::Human, "account", "ACCOUNTS"), (AccountKind::Agent, "ai", "AI")] {
            for a in accounts.iter().filter(|a| a.kind == kind) {
                nav.push((format!("{prefix}:{}", a.id), a.display_name.clone(), a.user_id.clone(), section, kind == AccountKind::Agent, a.avatar.clone()));
            }
        }

        // Plain data for the account page; the Slint struct is built on the UI thread.
        let mut account_data: Option<(AccountSummary, Option<String>, Option<String>)> = None;
        let vault_list = self.vault_list().await;
        let vault_names: Vec<SharedString> = vault_list.iter().map(|(_, n)| s(n)).collect();
        // This login (session): 2 verified, 1 not, 0 not signed in; and its device id.
        let mut session = (0, String::new());
        let mut identity = (false, false);
        let mut agent = AgentForm::default();
        let mut models: Vec<SharedString> = Vec::new();
        let mut image_models: Vec<SharedString> = Vec::new();
        let mut defaults = (String::new(), String::new());
        let mut detect = String::new();
        if let Some(rest) = id.strip_prefix("account:")
            && let Ok(aid) = rest.parse::<AccountId>()
            && let Some(a) = accounts.iter().find(|a| a.id == aid)
        {
            let (label, proxy) = self.mgr.details(aid).await.unwrap_or_default();
            if let Some(m) = &a.avatar {
                self.fetch_avatars(aid, [m.clone()]);
            }
            account_data = Some((a.clone(), label, proxy));
            if let Some(client) = self.mgr.client(aid).await {
                let verified = i32::from(whisker_core::verify::own_session(&client).await);
                session = (verified, client.device_id().map(|d| d.to_string()).unwrap_or_default());
                // What this device already knows, so the page opens at once;
                // asking the server (a keys query) happens after it's shown.
                let known = whisker_core::verify::known_identity(&client).await;
                identity = (known.unwrap_or(false), whisker_core::verify::recovery_on(&client));
                if known.is_none() {
                    let me = self.clone();
                    self.spawn(async move {
                        if whisker_core::verify::has_identity(&client).await {
                            let id = aid.to_string();
                            me.ui(move |u| {
                                let mut f = u.get_account_form();
                                if f.id.as_str() == id {
                                    f.has_identity = true;
                                    u.set_account_form(f);
                                }
                            });
                        }
                    });
                }
            }
        }
        if let Some(rest) = id.strip_prefix("ai:")
            && let Ok(aid) = rest.parse::<AccountId>()
            && let Some(a) = accounts.iter().find(|a| a.id == aid)
        {
            let cfgs = agents_in(&self.mgr, &a.vault).await;
            let cfg = cfgs.iter().find(|c| c.account == aid);
            *VISION.lock().unwrap() = None;
            agent = agent_form::to_form(aid, &a.display_name, cfg);
            agent.standing = self.standing_list(&a.vault, aid).await.into();
            // For its writing style.
            account_data = Some((a.clone(), None, None));
            // Opening the page again drops an import that wasn't saved.
            self.st.lock().unwrap().pending_cards.remove(&aid);
            // The card's picture is decoded after the page shows (it can be big).
            self.ui(|u| u.set_card_picture(Image::default()));
            let (me, vault) = (self.clone(), a.vault.clone());
            self.spawn(async move {
                let png = me.card_picture(&vault, aid).await;
                me.show_card_picture(png).await;
            });
            if let Some(d) = self.st.lock().unwrap().detected.get(&aid) {
                models = d.models.iter().map(s).collect();
                image_models = d.vision.iter().map(s).collect();
                defaults = (d.default_model.clone().unwrap_or_default(), d.default_vision.clone().unwrap_or_default());
                *VISION.lock().unwrap() = Some(d.vision.iter().cloned().collect());
                detect = format!("✓ {} · {} models", d.service, d.models.len());
            } else if let Some(c) = cfg
                && !c.api.url.is_empty()
            {
                // List the models in the background, so both pickers have them.
                detect = format!("✓ {}", c.api.service);
                let (me, url) = (self.clone(), c.api.url.clone());
                self.spawn(async move { me.detect_api(aid, url, String::new()).await });
            }
        }
        let px = self.avatars.clone();
        let general = id == "general";
        let account_page = id.starts_with("account:");
        let shown_account = account_data.as_ref().map(|(a, _, _)| a.id);
        let acct_writing = shown_account.and_then(|a| self.st.lock().unwrap().writing.get(&a).cloned()).unwrap_or_default();
        self.ui(move |u| {
            let nav: Vec<NavItem> = ui::with(|m| {
                nav.iter()
                    .map(|(id, title, sub, section, robot, mxc)| {
                        let (initial, hue) = initial_hue(title);
                        NavItem {
                            id: s(id),
                            title: s(title),
                            subtitle: s(sub),
                            section: s(section),
                            initial,
                            hue,
                            avatar: m.avatar(mxc, &px),
                            robot: *robot,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_nav(ModelRc::new(VecModel::from(nav)));
            u.set_nav_selected(s(&id));
            let account_form = match &account_data {
                Some((a, label, proxy)) => {
                    let (initial, hue) = initial_hue(&a.display_name);
                    AccountForm {
                        id: s(a.id.to_string()),
                        user_id: s(&a.user_id),
                        display_name: s(a.profile_name.clone().unwrap_or_default()),
                        initial,
                        hue,
                        avatar: ui::with(|m| m.avatar(&a.avatar, &px)).unwrap_or_default(),
                        is_agent: a.kind == AccountKind::Agent,
                        label: s(label.clone().unwrap_or_default()),
                        tags: s(a.tags.iter().cloned().collect::<Vec<_>>().join(", ")),
                        proxy: s(proxy.clone().unwrap_or_default()),
                        session_verified: session.0,
                        session_id: s(&session.1),
                        has_identity: identity.0,
                        recovery_on: identity.1,
                        recovery_key: s(""),
                        vault: vault_list.iter().position(|(v, _)| *v == a.vault).unwrap_or(0) as i32,
                        vaults: ModelRc::new(VecModel::from(vault_names.clone())),
                        ..AccountForm::default()
                    }
                }
                None => AccountForm::default(),
            };
            let mut account_form = account_form;
            if account_data.is_some() {
                apply_style(&mut account_form, &acct_writing);
            }
            u.set_account_form(account_form);
            // A new AI starts where its model is picked.
            if !agent.exists {
                u.set_ai_tab(s("model"));
            }
            u.set_agent_form(agent);
            u.set_models(ModelRc::new(VecModel::from(models)));
            u.set_image_models(ModelRc::new(VecModel::from(image_models)));
            u.set_default_model(s(&defaults.0));
            u.set_default_image_model(s(&defaults.1));
            u.set_detect_status(s(detect));
            u.set_test_status(s(""));
            u.set_settings_message(s(""));
            u.set_screen(2);
        });
        if let Some(aid) = shown_account
            && account_page
        {
            self.load_devices(aid);
        }
        if general {
            self.show_media_cache_used().await;
        }
    }

    /// (account id, nickname, tags, proxy) from the account page.
    pub(crate) async fn save_account(&self, (id, label, tags, proxy): (String, String, String, String)) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        let r = async {
            self.mgr.set_label(id, Some(label)).await?;
            self.mgr.set_tags(id, split_tags(&tags)).await?;
            self.mgr.set_proxy(id, Some(proxy)).await
        }
        .await;
        self.settings_msg(match r {
            Ok(()) => "Saved.".to_owned(),
            Err(e) => format!("{e:#}"),
        });
    }

    pub(crate) fn settings_account(&self) -> Option<AccountId> {
        let ui = self.ui.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = slint::invoke_from_event_loop(move || {
            let _ = tx.send(ui.upgrade().map(|u| u.get_nav_selected().to_string()));
        });
        let sel = rx.recv_timeout(Duration::from_secs(2)).ok().flatten()?;
        sel.split_once(':').and_then(|(_, id)| id.parse().ok())
    }

    pub(crate) async fn recover(&self, key: String) {
        let Some(id) = self.settings_account() else { return };
        self.settings_msg("Restoring keys…");
        let r = self.mgr.recover(id, &key).await;
        if r.is_ok() {
            // The recovery key also makes this session trust the account's
            // keys: the page says verified as soon as it does.
            let c = self.clone();
            self.spawn(async move { c.watch_own_verified(id).await });
        }
        self.settings_msg(match r {
            Ok(()) => "Keys restored, and this session is verified with them. Older encrypted messages will show when you reopen a room.".to_owned(),
            Err(e) => format!("Couldn't restore keys: {e:#}"),
        });
        let mut st = self.st.lock().unwrap();
        st.messages.retain(|(a, _), _| *a != id);
        st.older.retain(|(a, _), _| *a != id);
    }

    pub(crate) async fn logout(&self, id: String) {
        let Ok(a) = id.parse::<AccountId>() else { return };
        if let Some(h) = self.st.lock().unwrap().agents.remove(&a) {
            h.abort();
        }
        match self.mgr.logout(a).await {
            Ok(()) => {
                {
                    let mut st = self.st.lock().unwrap();
                    if st.account == Some(a) {
                        st.account = None;
                        st.room = None;
                    }
                }
                self.ui(|u| u.set_screen(1));
                self.refresh_accounts().await;
            }
            Err(e) => self.settings_msg(format!("{e:#}")),
        }
    }

    pub(crate) async fn vault_of(&self, id: AccountId) -> Option<VaultId> {
        self.mgr.accounts().await.into_iter().find(|a| a.id == id).map(|a| a.vault)
    }

    pub(crate) async fn detect_api(&self, account: AccountId, url: String, key: String) {
        self.ui(|u| u.set_detect_status(s("Connecting…")));
        // An empty key field means "use the saved one".
        let key = if key.trim().is_empty() {
            match self.vault_of(account).await {
                Some(v) => agents_in(&self.mgr, &v).await.into_iter().find(|c| c.account == account).and_then(|c| c.api.api_key),
                None => None,
            }
        } else {
            Some(key)
        };
        // Through the AI account's proxy, like its replies.
        let proxy = self.mgr.details(account).await.and_then(|d| d.1);
        match whisker_agent::detect_via(&url, key.as_deref(), proxy.as_deref()).await {
            Ok(d) => {
                let status = format!(
                    "✓ {} ({}) · {} models",
                    d.service,
                    if d.format == whisker_agent::ApiFormat::AnthropicMessages { "Anthropic-style" } else { "OpenAI-style" },
                    d.models.len()
                );
                let models: Vec<SharedString> = d.models.iter().map(s).collect();
                let vision: Vec<SharedString> = d.vision.iter().map(s).collect();
                *VISION.lock().unwrap() = Some(d.vision.iter().cloned().collect());
                let chat = d.default_model.clone().unwrap_or_default();
                let eyes = d.default_vision.clone().unwrap_or_default();
                self.st.lock().unwrap().detected.insert(account, d);
                self.ui(move |u| {
                    u.set_models(ModelRc::new(VecModel::from(models)));
                    u.set_image_models(ModelRc::new(VecModel::from(vision)));
                    u.set_default_model(s(chat));
                    u.set_default_image_model(s(eyes));
                    u.set_detect_status(s(status));
                });
            }
            Err(e) => {
                let m = format!("✗ {e:#}");
                self.ui(move |u| u.set_detect_status(s(m)));
            }
        }
    }

    pub(crate) async fn agent_config(&self, f: &AgentForm) -> Result<(AccountId, VaultId, whisker_agent::AgentConfig)> {
        let id: AccountId = f.account.parse()?;
        let vault = self.vault_of(id).await.ok_or_else(|| anyhow::anyhow!("that account is locked"))?;
        let old = agents_in(&self.mgr, &vault).await.into_iter().find(|c| c.account == id);
        let (detected, pending) = {
            let st = self.st.lock().unwrap();
            (st.detected.get(&id).cloned(), st.pending_cards.get(&id).cloned())
        };
        let base = match &pending {
            Some(p) => p.as_ref().map(|(c, _)| c.clone()),
            None => old.as_ref().and_then(|o| o.card.clone()),
        };
        let cfg = agent_form::from_form(id, f, old.as_ref(), detected.as_ref(), base.as_ref())?;
        Ok((id, vault, cfg))
    }

    pub(crate) async fn save_agent(&self, f: AgentForm) {
        let (id, vault, cfg) = match self.agent_config(&f).await {
            Ok(x) => x,
            Err(e) => return self.settings_msg(format!("{e:#}")),
        };
        let mut cfgs = agents_in(&self.mgr, &vault).await;
        cfgs.retain(|c| c.account != id);
        cfgs.push(cfg.clone());
        if let Err(e) = save_agents(&self.mgr, &vault, &cfgs).await {
            return self.settings_msg(format!("{e:#}"));
        }
        // A newly imported (or removed) card's picture.
        let pending = self.st.lock().unwrap().pending_cards.remove(&id);
        if let Some(p) = pending {
            let text = p.and_then(|(_, png)| png).map(|b| whisker_agent::card::encode_base64(&b)).unwrap_or_default();
            if let Err(e) = self.mgr.set_extra(&vault, &whisker_agent::card::picture_key(id), &text).await {
                tracing::warn!("couldn't save the card picture: {e:#}");
            }
        }
        if let Some(h) = self.st.lock().unwrap().agents.remove(&id) {
            h.abort();
        }
        let msg = if cfg.enabled {
            match whisker_agent::spawn(cfg.clone(), self.mgr.clone()) {
                Ok(h) => {
                    self.st.lock().unwrap().agents.insert(id, h);
                    "Saved. The AI is running."
                }
                Err(_) => "Saved, but the AI couldn't start.",
            }
        } else {
            "Saved. The AI is turned off."
        };
        // Pictures on, but nothing that can look at them.
        let blind = cfg.see_images && cfg.image_model.trim().is_empty() && {
            let st = self.st.lock().unwrap();
            match st.detected.get(&id) {
                Some(d) if !d.vision.is_empty() => !d.vision.contains(&cfg.api.model),
                _ => !whisker_agent::api::looks_vision(&cfg.api.model),
            }
        };
        if blind {
            self.settings_msg(format!(
                "{msg} But {} may not be able to see pictures: pick a Picture model under \"Let the AI see pictures\", or it will guess at them.",
                cfg.api.model
            ));
        } else {
            self.settings_msg(msg);
        }
        let name = f.name.to_string();
        let mut form = agent_form::to_form(id, &name, Some(&cfg));
        if let Some(vault) = self.vault_of(id).await {
            form.standing = self.standing_list(&vault, id).await.into();
        }
        self.ui(move |u| u.set_agent_form(form));
    }

    /// `account`'s standing instructions in force, one per line, for its page.
    pub(crate) async fn standing_list(&self, vault: &str, account: AccountId) -> String {
        let memory: whisker_agent::memory::Memory = self.mgr.extra(vault, &whisker_agent::memory::vault_key(account)).await.unwrap_or_default();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        memory.all_standing(now).iter().map(|(_, s)| format!("• {}", s.describe(now))).collect::<Vec<_>>().join("\n")
    }

    /// The saved picture of `account`'s character card.
    pub(crate) async fn card_picture(&self, vault: &str, account: AccountId) -> Option<Vec<u8>> {
        let text: String = self.mgr.extra(vault, &whisker_agent::card::picture_key(account)).await?;
        whisker_agent::card::decode_base64(&text).ok().filter(|b| !b.is_empty())
    }

    pub(crate) async fn show_card_picture(&self, png: Option<Vec<u8>>) {
        // Decoding a big picture is slow: off the async workers.
        let px = tokio::task::spawn_blocking(move || png.and_then(|b| decode(&b, 512, 512, false))).await.ok().flatten();
        self.ui(move |u| u.set_card_picture(px.map(Image::from_rgba8).unwrap_or_default()));
    }

    /// Character card buttons on an AI's page: "import", "export-json",
    /// "export-png", "remove" and "use-profile" (the card's name and
    /// picture for the AI's account).
    pub(crate) async fn card_action(&self, action: String, f: AgentForm) {
        let Ok(id) = f.account.parse::<AccountId>() else { return };
        let Some(vault) = self.vault_of(id).await else { return self.settings_msg("That account is locked.") };
        let saved = agents_in(&self.mgr, &vault).await.into_iter().find(|c| c.account == id);
        let pending = self.st.lock().unwrap().pending_cards.get(&id).cloned();
        // The card and picture as they stand: imported, else saved.
        let (base, png) = match pending {
            Some(p) => p.map(|(c, png)| (Some(c), png)).unwrap_or_default(),
            None => (saved.as_ref().and_then(|c| c.card.clone()), self.card_picture(&vault, id).await),
        };
        match action.as_str() {
            "clear-memory" => {
                let running = self.st.lock().unwrap().agents.remove(&id);
                if let Some(h) = &running {
                    h.abort();
                    // Let a save that was under way finish before it's wiped.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let r = self.mgr.set_extra(&vault, &whisker_agent::memory::vault_key(id), &whisker_agent::memory::Memory::default()).await;
                if running.is_some()
                    && let Some(cfg) = saved.filter(|c| c.enabled)
                    && let Ok(h) = whisker_agent::spawn(cfg, self.mgr.clone())
                {
                    self.st.lock().unwrap().agents.insert(id, h);
                }
                self.settings_msg(match r {
                    Ok(()) => "Memory cleared: the AI starts fresh in every room.".to_owned(),
                    Err(e) => format!("Couldn't clear the memory: {e:#}"),
                });
            }
            "clear-standing" => {
                let running = self.st.lock().unwrap().agents.remove(&id);
                if let Some(h) = &running {
                    h.abort();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let key = whisker_agent::memory::vault_key(id);
                let mut memory: whisker_agent::memory::Memory = self.mgr.extra(&vault, &key).await.unwrap_or_default();
                memory.clear_standing();
                let r = self.mgr.set_extra(&vault, &key, &memory).await;
                if running.is_some()
                    && let Some(cfg) = saved.filter(|c| c.enabled)
                    && let Ok(h) = whisker_agent::spawn(cfg, self.mgr.clone())
                {
                    self.st.lock().unwrap().agents.insert(id, h);
                }
                let mut form = f.clone();
                form.standing = "".into();
                self.ui(move |u| u.set_agent_form(form));
                self.settings_msg(match r {
                    Ok(()) => "Standing instructions cleared.".to_owned(),
                    Err(e) => format!("Couldn't clear them: {e:#}"),
                });
            }
            "import" => {
                let Some(bytes) = pick_file("Import a character card", &["png", "json"]).await else { return };
                match whisker_agent::card::import(&bytes) {
                    Ok(imp) => {
                        let msg = format!(
                            "Imported {}{}. Check it below, then press Save.",
                            imp.card.name,
                            if imp.png.is_some() { " with its picture" } else { "" }
                        );
                        let form = f.clone().with_card(Some(&imp.card));
                        self.show_card_picture(imp.png.clone()).await;
                        self.st.lock().unwrap().pending_cards.insert(id, Some((imp.card, imp.png)));
                        self.ui(move |u| u.set_agent_form(form));
                        self.settings_msg(msg);
                    }
                    Err(e) => self.settings_msg(format!("Couldn't import that card: {e:#}")),
                }
            }
            "remove" => {
                self.st.lock().unwrap().pending_cards.insert(id, None);
                let form = f.clone().with_card(None);
                self.show_card_picture(None).await;
                self.ui(move |u| u.set_agent_form(form));
                self.settings_msg("Card removed. Press Save to keep it that way.");
            }
            "export-json" | "export-png" => {
                let card = match agent_form::card_from_form(&f, base.as_ref()) {
                    Ok(Some(c)) => c,
                    Ok(None) => return self.settings_msg("There's no card to export."),
                    Err(e) => return self.settings_msg(format!("{e:#}")),
                };
                let png_out = action == "export-png";
                let bytes = if png_out {
                    // Cards travel inside a picture: the card's own, or one picked now.
                    let picture = match png {
                        Some(p) => p,
                        None => {
                            let Some(raw) = pick_file("Choose a picture for the card", IMAGE_EXTS).await else { return };
                            match to_png(&raw) {
                                Some(p) => p,
                                None => return self.settings_msg("Couldn't read that picture."),
                            }
                        }
                    };
                    match card.to_png(&picture) {
                        Ok(b) => b,
                        Err(e) => return self.settings_msg(format!("Couldn't export: {e:#}")),
                    }
                } else {
                    serde_json::to_vec_pretty(&card.to_v3()).expect("cards serialize")
                };
                let name = format!("{}.{}", safe_file_name(&card.name), if png_out { "png" } else { "json" });
                let Some(path) = save_file_as("Export character card", name).await else { return };
                let r = match tokio::fs::write(&path, bytes).await {
                    Ok(()) => finish_save(&path, if png_out { "image/png" } else { "application/json" }).await,
                    Err(e) => Err(e.to_string()),
                };
                self.settings_msg(match r {
                    Ok(shown) => format!("Exported to {shown}"),
                    Err(e) => format!("Couldn't export: {e}"),
                });
            }
            "use-profile" => {
                let Some(client) = self.mgr.client(id).await else { return };
                let name = f.card_name.trim().to_owned();
                if name.is_empty() {
                    return self.settings_msg("The character needs a name first.");
                }
                self.settings_msg("Updating the AI's profile…");
                let mut r = whisker_core::rooms::set_display_name(&client, &name).await;
                if r.is_ok()
                    && let Some(p) = png
                {
                    r = whisker_core::rooms::set_avatar_data(&client, p).await;
                }
                match r {
                    Ok(()) => {
                        self.mgr.refresh_profile(id).await;
                        self.refresh_accounts().await;
                        self.settings_msg(format!("The AI's account is now called {name}."));
                    }
                    Err(e) => self.settings_msg(format!("Couldn't update the profile: {e:#}")),
                }
            }
            _ => {}
        }
    }

    /// Narrows the AI page's model list to names containing `q`.
    pub(crate) async fn filter_models(&self, q: String) {
        let Some(id) = self.settings_account() else { return };
        // Nothing listed yet: leave whatever the page shows.
        let Some(all) = self.st.lock().unwrap().detected.get(&id).map(|d| d.models.clone()) else { return };
        let models = matching(&all, &q);
        self.ui(move |u| u.set_models(ModelRc::new(VecModel::from(models))));
    }

    pub(crate) async fn filter_image_models(&self, q: String) {
        let Some(id) = self.settings_account() else { return };
        let Some(all) = self.st.lock().unwrap().detected.get(&id).map(|d| d.vision.clone()) else { return };
        let models = matching(&all, &q);
        self.ui(move |u| u.set_image_models(ModelRc::new(VecModel::from(models))));
    }

    pub(crate) async fn test_agent(&self, f: AgentForm) {
        self.ui(|u| u.set_test_status(s("Asking the model…")));
        let msg = match self.agent_config(&f).await {
            Err(e) => format!("✗ {e:#}"),
            // Through the AI account's proxy, like its replies.
            Ok((_, _, cfg)) => match Llm::new(cfg.api.clone(), cfg.max_tokens.min(300), cfg.extra_params.clone(), self.mgr.details(cfg.account).await.and_then(|d| d.1).as_deref())
                .map(|l| l.with_venice(cfg.venice()))
            {
                Err(e) => format!("✗ {e:#}"),
                Ok(llm) => match tokio::time::timeout(Duration::from_secs(60), llm.test()).await {
                    Ok(Ok(reply)) => format!("✓ It works. The model said: “{}”", short_reply(&reply)),
                    Ok(Err(e)) => format!("✗ {e:#}"),
                    Err(_) => "✗ No answer after a minute. The model may be overloaded, or the address may be wrong.".into(),
                },
            },
        };
        self.ui(move |u| u.set_test_status(s(msg)));
    }

    pub(crate) async fn remove_agent(&self) {
        let Some(id) = self.settings_account() else { return };
        let Some(vault) = self.vault_of(id).await else { return };
        let mut cfgs = agents_in(&self.mgr, &vault).await;
        cfgs.retain(|c| c.account != id);
        if let Err(e) = save_agents(&self.mgr, &vault, &cfgs).await {
            return self.settings_msg(format!("{e:#}"));
        }
        if let Some(h) = self.st.lock().unwrap().agents.remove(&id) {
            h.abort();
        }
        self.open_settings(format!("ai:{id}")).await;
        self.settings_msg("AI setup removed. The account stays logged in.");
    }

    pub(crate) async fn change_passphrase(&self, old: String, new: String) {
        let keyed = self.st.lock().unwrap().keyfiles.get("new").is_some_and(|k| !k.is_empty());
        if new.chars().count() < 8 && !keyed {
            return self.settings_msg("Use at least 8 characters for the new passphrase (or keyfiles).");
        }
        let (old, new) = match (self.with_keyfiles("old", &old), self.with_keyfiles("new", &new)) {
            (Ok(o), Ok(n)) => (o, n),
            (Err(e), _) | (_, Err(e)) => return self.settings_msg(e),
        };
        let account = self.st.lock().unwrap().account;
        let vault = match account {
            Some(a) => self.vault_of(a).await,
            None => self.st.lock().unwrap().active_vault.clone(),
        };
        let Some(vault) = vault else { return self.settings_msg("Unlock a vault first.") };
        self.settings_msg(match self.mgr.change_passphrase(&vault, &old, &new).await {
            Ok(()) => "Passphrase changed.".to_owned(),
            Err(e) => format!("{e:#}"),
        });
    }

    /// `pass` with the keyfiles picked for `slot` (which are then
    /// forgotten), or why a keyfile couldn't be read.
    pub(crate) fn with_keyfiles(&self, slot: &str, pass: &str) -> Result<zeroize::Zeroizing<String>, String> {
        let files = self.st.lock().unwrap().keyfiles.remove(slot).unwrap_or_default();
        self.show_keyfiles();
        whisker_core::vault::with_keyfiles(pass, &files).map_err(|e| format!("Couldn't read a keyfile: {e}"))
    }

    /// Shows the keyfiles picked for each passphrase box (their names).
    pub(crate) fn show_keyfiles(&self) {
        let names = |k: &str| -> Vec<SharedString> {
            self.st.lock().unwrap().keyfiles.get(k).map(|l| l.iter().map(|p| s(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())).collect()).unwrap_or_default()
        };
        let all = [names("unlock"), names("hidden"), names("old"), names("new")];
        self.ui(move |u| {
            let [a, b, c, d] = all.clone();
            let k = u.global::<Keyfiles>();
            k.set_unlock(ModelRc::new(VecModel::from(a)));
            k.set_hidden(ModelRc::new(VecModel::from(b)));
            k.set_old(ModelRc::new(VecModel::from(c)));
            k.set_new(ModelRc::new(VecModel::from(d)));
        });
    }

    pub(crate) async fn add_keyfiles(&self, slot: String) {
        let picked = pick_paths("Pick keyfiles", &[], true).await;
        if picked.is_empty() {
            return;
        }
        {
            let mut st = self.st.lock().unwrap();
            let list = st.keyfiles.entry(slot).or_default();
            for p in picked {
                if !list.contains(&p) {
                    list.push(p);
                }
            }
        }
        self.show_keyfiles();
    }

    pub(crate) async fn clear_keyfiles(&self, slot: String) {
        self.st.lock().unwrap().keyfiles.remove(&slot);
        self.show_keyfiles();
    }

    /// Writes a new random keyfile where the user says.
    pub(crate) async fn make_keyfile(&self) {
        let Some(path) = save_file_as("Save the new keyfile", "whisker.key".to_owned()).await else { return };
        if let Err(e) = whisker_core::vault::make_keyfile(&path) {
            return self.keyfile_msg(format!("Couldn't write the keyfile: {e}"));
        }
        let msg = match finish_save(&path, "application/octet-stream").await {
            Ok(shown) => format!("Keyfile saved to {shown}. Add it with Keyfiles… Keep a copy somewhere safe: without it the vault won't open."),
            Err(e) => format!("Couldn't save the keyfile: {e}"),
        };
        self.keyfile_msg(msg);
    }

    /// Said where the keyfile was asked for: the unlock screen, or settings.
    pub(crate) fn keyfile_msg(&self, m: String) {
        self.ui(move |u| {
            if u.get_screen() == 0 {
                u.set_error(s(&m));
            } else {
                u.set_settings_message(s(&m));
            }
        });
    }
}

/// Puts account writing style `w` on the account page's form.
pub(crate) fn apply_style(f: &mut AccountForm, w: &writing::AccountWriting) {
    f.style_mode = w.mode as i32;
    f.style_lower = w.own.as_ref().is_some_and(|o| o.lowercase);
    f.style_stop = w.own.as_ref().is_some_and(|o| o.full_stop);
    f.style_uk = w.own.as_ref().is_some_and(|o| o.british);
    f.style_nose = w.own.as_ref().is_some_and(|o| o.nose);
    f.style_emoji = w.own.as_ref().is_some_and(|o| o.emoji);
    f.style_ellipsis = w.own.as_ref().is_some_and(|o| o.ellipsis);
    f.style_calm = w.own.as_ref().is_some_and(|o| o.calm);
    f.style_all_lower = w.own.as_ref().is_some_and(|o| o.all_lower);
    f.style_no_apostrophes = w.own.as_ref().is_some_and(|o| o.no_apostrophes);
    f.style_loud = w.own.as_ref().is_some_and(|o| o.loud);
    f.style_no_question = w.own.as_ref().is_some_and(|o| o.no_question);
    f.style_furry = w.own.as_ref().is_some_and(|o| o.furry);
    f.style_words = ModelRc::new(VecModel::from(style_words(w.own.as_ref())));
    f.style_rules = s(&w.words);
}
