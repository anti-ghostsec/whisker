//! More settings, and updates.

use crate::*;

impl Ctl {
    pub(crate) fn set_dev_mode(&self, on: bool) {
        self.change(|p| p.developer_mode = on);
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    pub(crate) fn set_collapse_notices(&self, on: bool) {
        self.change(|p| p.collapse_notices = on);
    }

    pub(crate) fn set_quiet_counts(&self, on: bool) {
        self.change(|p| p.quiet_counts = on);
    }

    pub(crate) fn set_boxes_on_tap(&self, on: bool) {
        self.change(|p| p.boxes_on_tap = on);
    }

    pub(crate) fn set_utc_times(&self, on: bool) {
        self.change(|p| p.utc_times = on);
        self.schedule_rooms();
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    pub(crate) fn set_show_hidden(&self, on: bool) {
        self.change(|p| p.show_hidden = on);
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    /// Queues copying `account`'s room keys (for `rooms`, or every room)
    /// to its twins, both ways when `both`. Nothing unless Settings → Share
    /// room keys between twin accounts is on.
    pub(crate) async fn queue_twin_keys(&self, account: AccountId, rooms: Option<Vec<OwnedRoomId>>, both: bool) {
        if !self.settings.lock().unwrap().twin_keys {
            return;
        }
        for twin in whisker_core::twins::twins_of(&self.mgr, account).await {
            let pairs = if both { vec![(account, twin), (twin, account)] } else { vec![(account, twin)] };
            for pair in pairs {
                let start = {
                    let mut st = self.st.lock().unwrap();
                    let fresh = !st.twin_queue.contains_key(&pair);
                    let entry = st.twin_queue.entry(pair).or_insert_with(|| Some(HashSet::new()));
                    match (&rooms, entry.as_mut()) {
                        (Some(r), Some(set)) => set.extend(r.iter().cloned()),
                        _ => *entry = None,
                    }
                    fresh
                };
                if start {
                    let c = self.clone();
                    self.spawn(async move {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        let Some(rooms) = c.st.lock().unwrap().twin_queue.remove(&pair) else { return };
                        let rooms: Option<Vec<OwnedRoomId>> = rooms.map(|r| r.into_iter().collect());
                        match whisker_core::twins::copy_keys(&c.mgr, pair.0, pair.1, rooms.as_deref()).await {
                            // The keys arriving set off the usual redecrypting.
                            Ok((n, _)) if n > 0 => tracing::info!("copied {n} room keys to a twin account"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!("couldn't copy room keys to a twin account: {e:#}"),
                        }
                    });
                }
            }
        }
    }

    pub(crate) fn set_twin_keys(&self, on: bool) {
        self.change(|p| p.twin_keys = on);
        // Turned on: everything they share, both ways.
        if on {
            let c = self.clone();
            self.spawn(async move {
                let synced: Vec<AccountId> = c.st.lock().unwrap().synced.iter().copied().collect();
                for a in synced {
                    c.queue_twin_keys(a, None, false).await;
                }
            });
        }
    }

    pub(crate) fn set_forward_as_is(&self, on: bool) {
        self.change(|p| p.forward_as_is = on);
    }

    pub(crate) fn set_forward_confirm(&self, on: bool) {
        self.change(|p| p.forward_confirm = on);
    }

    pub(crate) fn set_auto_update(&self, on: bool) {
        self.change(|p| p.auto_update = on);
        if on {
            let c = self.clone();
            self.spawn(async move { c.look_for_update(false).await });
        }
    }

    /// Shows where updating has got to on the Settings page. `version`: the
    /// newer Whisker that can be installed (empty: none), when that changed.
    pub(crate) fn show_update(&self, status: impl Into<String>, version: Option<String>, busy: bool) {
        let status = status.into();
        self.ui(move |u| {
            let p = u.global::<Prefs>();
            p.set_update_status(s(status));
            if let Some(v) = version {
                p.set_update_version(s(v));
            }
            p.set_update_busy(busy);
        });
    }

    /// "Check for updates" on the Settings page.
    pub(crate) async fn check_update(&self) {
        self.look_for_update(true).await;
    }

    /// "What's new" on the Settings page: this version's release notes,
    /// from GitHub (through an account's proxy, as updates are).
    pub(crate) async fn whats_new(&self) {
        let version = whisker_core::update::current();
        self.show_update(format!("Asking GitHub what's new in {version}…"), None, true);
        let proxy = self.mgr.any_proxy().await.map(|p| whisker_core::circuit::app(&p, "updates"));
        match whisker_core::update::notes(version, proxy.as_deref()).await {
            Ok(notes) => {
                let notes = if notes.is_empty() { "This version came without notes.".to_owned() } else { notes };
                let title = format!("WHAT'S NEW IN {version} (THIS VERSION)");
                self.ui(move |u| {
                    let p = u.global::<Prefs>();
                    p.set_update_notes(s(notes));
                    p.set_update_notes_title(s(title));
                });
                self.show_update("", None, false);
            }
            Err(e) => self.show_update(format!("Couldn't get the notes: {e:#}"), None, false),
        }
    }

    /// Asks whether there's a newer Whisker. `asked`: someone pressed the
    /// button, so every outcome is said; else only a newer one is, and it's
    /// installed when updating by itself is on (phones only say so:
    /// Android asks before installing anything).
    pub(crate) async fn look_for_update(&self, asked: bool) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static LOOKING: AtomicBool = AtomicBool::new(false);
        if LOOKING.swap(true, Ordering::SeqCst) {
            return;
        }
        if asked {
            self.show_update("Looking for a newer Whisker…", None, true);
        }
        let proxy = self.mgr.any_proxy().await.map(|p| whisker_core::circuit::app(&p, "updates"));
        let found = whisker_core::update::check(proxy.as_deref()).await;
        LOOKING.store(false, Ordering::SeqCst);
        match found {
            Ok(Some(update)) => {
                let (version, can) = (update.version.clone(), update.installable());
                let notes = update.notes.clone();
                let title = format!("WHAT'S NEW IN {version}");
                self.ui(move |u| {
                    let p = u.global::<Prefs>();
                    p.set_update_notes(s(notes));
                    p.set_update_notes_title(s(title));
                });
                self.st.lock().unwrap().update = Some(update);
                if !can {
                    return self.show_update(format!("Whisker {version} is out, but it can't be installed from here: get it from Whisker's releases page."), Some(String::new()), false);
                }
                self.show_update(format!("Whisker {version} is available."), Some(version.clone()), false);
                if asked {
                    return;
                }
                if cfg!(target_os = "android") {
                    self.status(format!("Whisker {version} is available: Settings → Updates."));
                } else if self.settings.lock().unwrap().auto_update {
                    self.install_update().await;
                }
            }
            Ok(None) if asked => self.show_update("This is the newest Whisker.", Some(String::new()), false),
            Ok(None) => {}
            Err(e) if asked => self.show_update(format!("Couldn't look for updates: {e:#}"), None, false),
            Err(e) => tracing::info!("couldn't look for updates: {e:#}"),
        }
    }

    /// Downloads the newer Whisker that was found, checks it's signed with
    /// Whisker's key, and installs it (Android: hands it to the installer).
    pub(crate) async fn install_update(&self) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static INSTALLING: AtomicBool = AtomicBool::new(false);
        let Some(update) = self.st.lock().unwrap().update.clone() else { return };
        if INSTALLING.swap(true, Ordering::SeqCst) {
            return;
        }
        let version = update.version.clone();
        self.show_update(format!("Downloading Whisker {version}…"), None, true);
        let proxy = self.mgr.any_proxy().await.map(|p| whisker_core::circuit::app(&p, "updates"));
        let progress = {
            let (c, version, size, last) = (self.clone(), version.clone(), update.size.filter(|s| *s > 0), AtomicU64::new(0));
            move |n: u64| {
                let Some(size) = size else { return };
                let pct = (n.saturating_mul(100) / size).min(100);
                if last.swap(pct, Ordering::Relaxed) != pct {
                    c.show_update(format!("Downloading Whisker {version}… {pct}%"), None, true);
                }
            }
        };
        #[cfg(not(target_os = "android"))]
        let done: Result<String, String> = async {
            let path = whisker_core::update::staging_path().map_err(|e| format!("{e:#}"))?;
            whisker_core::update::download(&update, proxy.as_deref(), &path, progress).await.map_err(|e| format!("{e:#}"))?;
            tokio::task::spawn_blocking(move || whisker_core::update::install(&path)).await.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"))?;
            Ok(format!("Whisker {version} is installed. Close Whisker and open it again to use it."))
        }
        .await;
        #[cfg(target_os = "android")]
        let done: Result<String, String> = async {
            let dir = droid::staging_dir().ok_or("Whisker's own folder can't be written to")?;
            let path = dir.join(format!("whisker-{version}.apk"));
            whisker_core::update::download(&update, proxy.as_deref(), &path, progress).await.map_err(|e| format!("{e:#}"))?;
            let saved = {
                let path = path.clone();
                tokio::task::spawn_blocking(move || droid::publish_to_downloads(&path, "application/vnd.android.package-archive")).await.map_err(|e| e.to_string())??
            };
            Ok(if droid::install(&saved) { format!("Android is asking to install Whisker {version}.") } else { format!("Whisker {version} is saved to {}: open it there to install it.", saved.shown) })
        }
        .await;
        INSTALLING.store(false, Ordering::SeqCst);
        match done {
            Ok(said) => {
                #[cfg(not(target_os = "android"))]
                {
                    self.st.lock().unwrap().update = None;
                }
                self.status(said.clone());
                self.show_update(said, Some(String::new()), false);
            }
            Err(e) => self.show_update(format!("Couldn't update: {e}"), None, false),
        }
    }

    pub(crate) fn set_typst(&self, on: bool) {
        self.change(|p| p.typst = on);
        // Messages with Typst in them show it typeset now (or plain again).
        if !on {
            self.st.lock().unwrap().link_cards.retain(|_, c| c.site != TYPST_CARD);
        }
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    pub(crate) fn set_allow_screenshots(&self, on: bool) {
        self.change(|p| p.allow_screenshots = on);
    }

    pub(crate) fn set_show_events(&self, on: bool) {
        self.change(|p| p.show_events = on);
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }
}
