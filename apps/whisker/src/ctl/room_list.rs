//! The account and room lists.

use crate::*;

impl Ctl {
    pub(crate) async fn refresh_accounts(&self) {
        self.refresh_accounts_only().await;
        self.refresh_rooms().await;
    }

    pub(crate) async fn refresh_accounts_only(&self) {
        let own: HashSet<String> = self.mgr.accounts().await.into_iter().map(|a| a.user_id).collect();
        self.st.lock().unwrap().own_ids = own;
        let filter = self.st.lock().unwrap().tag_filter.clone();
        let tags = self.mgr.all_tags().await;
        // A filter kept from before locking, for a tag no account here has:
        // it would hide them all, with no button left to clear it.
        let filter = filter.filter(|t| tags.contains(t));
        let list = self.mgr.accounts_tagged(filter.as_deref()).await;
        let tags: Vec<SharedString> = tags.iter().map(s).collect();

        let current = {
            let mut st = self.st.lock().unwrap();
            // Accounts come online one by one after unlock: until you pick
            // one, show the top one, even if another was ready first.
            let auto = !st.account_chosen && st.room.is_none() && list.first().map(|a| a.id) != st.account;
            if auto || st.account.is_none_or(|a| !list.iter().any(|x| x.id == a)) {
                st.account = list.first().map(|a| a.id);
                st.room = None;
            }
            st.account
        };
        self.note_account_vaults().await;
        self.sticker_vault_changed(false);
        let mut rows = Vec::new();
        for a in &list {
            let unread = self.account_unread(a.id).await;
            if let Some(m) = &a.avatar {
                self.fetch_avatars(a.id, [m.clone()]);
            }
            rows.push(AccountRow { a: a.clone(), unread });
        }
        let sel = current.and_then(|c| list.iter().find(|a| a.id == c)).cloned();
        let px = self.avatars.clone();
        self.ui(move |u| {
            ui::with(|m| {
                let items: Vec<AccountItem> = rows.iter().map(|r| account_item(m, &r.a, &px, true, r.unread)).collect();
                ui::sync_rows(&m.accounts, items, |a, b| a.id == b.id);
            });
            u.set_tags(ModelRc::new(VecModel::from(tags)));
            u.set_tag_filter(s(filter.unwrap_or_default()));
            let (id, name, user) = match &sel {
                Some(a) => (a.id.to_string(), a.display_name.clone(), a.user_id.clone()),
                None => Default::default(),
            };
            u.set_current_account(s(id));
            u.set_current_account_name(s(name));
            u.set_current_account_user(s(user));
        });
        self.show_account_problem().await;
    }

    /// Says above the room list what's wrong: accounts that didn't load
    /// (they're in no list, so nothing else would say so), else why the
    /// account shown doesn't sync.
    pub(crate) async fn show_account_problem(&self) {
        let missing = self.mgr.not_loaded().await;
        let (text, unloaded) = {
            let st = self.st.lock().unwrap();
            let missing: Vec<(&str, &str)> = missing.iter().filter_map(|(_, id, user)| st.failed.get(id).map(|m| (user.as_str(), m.as_str()))).collect();
            match problem_text(&missing) {
                Some(t) => (t, true),
                None => (st.account.and_then(|a| st.failed.get(&a).cloned()).unwrap_or_default(), false),
            }
        };
        self.ui(move |u| {
            u.set_account_problem(s(text));
            u.set_account_unloaded(unloaded);
        });
    }

    /// "Try again" on accounts that didn't load.
    pub(crate) async fn load_accounts_again(&self) {
        self.ui(|u| u.set_account_loading(true));
        for (vault, id, user) in self.mgr.not_loaded().await {
            // One that's still starting isn't started twice.
            if !self.st.lock().unwrap().failed.contains_key(&id) {
                continue;
            }
            match self.mgr.load_again(id).await {
                Ok(()) => {
                    self.st.lock().unwrap().failed.remove(&id);
                    // Its AI gave up when the account wasn't there.
                    let cfg = whisker_agent::agents_in(&self.mgr, &vault).await.into_iter().find(|c| c.account == id && c.enabled);
                    if let Some(Ok(h)) = cfg.map(|c| whisker_agent::spawn(c, self.mgr.clone()))
                        && let Some(old) = self.st.lock().unwrap().agents.insert(id, h)
                    {
                        old.abort();
                    }
                }
                Err(e) => {
                    tracing::warn!("{user} still doesn't load: {e:#}");
                    self.st.lock().unwrap().failed.insert(id, tidy_error(&format!("{e:#}")));
                }
            }
        }
        self.ui(|u| u.set_account_loading(false));
        self.refresh_accounts().await;
    }

    /// Refreshes the room list soon, at most a few times a second.
    pub(crate) fn schedule_rooms(&self) {
        {
            let mut st = self.st.lock().unwrap();
            if st.refresh_pending {
                return;
            }
            st.refresh_pending = true;
        }
        let c = self.clone();
        self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            c.st.lock().unwrap().refresh_pending = false;
            c.refresh_rooms().await;
        });
    }

    /// The count by an account's picture: its rooms' unread, counted as
    /// the room list counts them (without the lock's hidden events, and
    /// rooms read here before the server says so, or open, as read). It
    /// counted the server's raw numbers, so hidden events kept it up after
    /// every room's dot had gone.
    pub(crate) async fn account_unread(&self, account: AccountId) -> u64 {
        let Some(client) = self.mgr.client(account).await else { return 0 };
        let (cleared, open) = {
            let st = self.st.lock().unwrap();
            let cleared: HashMap<OwnedRoomId, u64> = st.cleared.iter().filter(|((a, _), _)| *a == account).map(|((_, r), n)| (r.clone(), *n)).collect();
            (cleared, st.room.clone().filter(|_| st.account == Some(account)))
        };
        client
            .joined_rooms()
            .iter()
            .map(|r| {
                let n = whisker_core::secure::unread(r);
                let read = open.as_deref() == Some(r.room_id()) || cleared.get(r.room_id()).is_some_and(|c| *c == n);
                if read { 0 } else { n }
            })
            .sum()
    }

    /// The counts by the accounts' pictures, recounted with the room list:
    /// the shown account's from the list just built (`shown`), the others'
    /// only once they've synced since they were last counted (every
    /// account's rooms were walked again on each refresh).
    pub(crate) async fn refresh_account_counts(&self, shown: Option<(AccountId, u64)>) {
        let stale: Vec<AccountId> = std::mem::take(&mut self.st.lock().unwrap().counts_stale).into_iter().filter(|a| shown.is_none_or(|s| *a != s.0)).collect();
        let mut counts: HashMap<String, i32> = shown.iter().map(|(a, n)| (a.to_string(), (*n).min(999) as i32)).collect();
        for id in stale {
            counts.insert(id.to_string(), self.account_unread(id).await.min(999) as i32);
        }
        self.ui(move |_| {
            ui::with(|m| {
                for i in 0..m.accounts.row_count() {
                    let Some(mut row) = m.accounts.row_data(i) else { continue };
                    if let Some(n) = counts.get(row.id.as_str()).copied().filter(|n| *n != row.unread) {
                        row.unread = n;
                        m.accounts.set_row_data(i, row);
                    }
                }
            });
        });
    }

    pub(crate) async fn refresh_rooms(&self) {
        let (account, room, search, synced) = {
            let st = self.st.lock().unwrap();
            (st.account, st.room.clone(), st.room_search.to_lowercase(), st.account.is_some_and(|a| st.synced.contains(&a)))
        };
        let Some(account) = account else {
            self.ui(|u| {
                ui::with(|m| m.rooms.set_vec(Vec::new()));
                u.set_loading_rooms(false);
            });
            return;
        };
        let rooms = self.mgr.rooms(account).await;
        self.fetch_avatars(account, rooms.iter().filter_map(|r| r.avatar.clone()));

        let current = room.as_ref().and_then(|id| rooms.iter().find(|r| &r.room_id == id)).cloned();
        // A room being previewed isn't in the list.
        let previewing = self.st.lock().unwrap().preview.as_ref().filter(|(p, _)| Some(&p.room_id) == room.as_ref()).map(|(p, _)| p.clone());
        let cleared = {
            let mut st = self.st.lock().unwrap();
            // Forget a local "read" once the server's count moves on.
            st.cleared.retain(|(a, r), n| *a != account || rooms.iter().any(|x| &x.room_id == r && x.unread == *n));
            (st.cleared.clone(), st.fresh.clone())
        };
        let (cleared, fresh) = cleared;
        // This account's count, as `account_unread` counts it.
        let total: u64 = rooms
            .iter()
            .filter(|r| !r.invite)
            .map(|r| {
                let read = room.as_ref() == Some(&r.room_id) || cleared.get(&(account, r.room_id.clone())).is_some_and(|n| *n == r.unread);
                if read { 0 } else { r.unread }
            })
            .sum();
        let c = self.clone();
        self.spawn(async move { c.refresh_account_counts(Some((account, total))).await });
        let closed = self.st.lock().unwrap().closed_spaces.clone();
        let ordered = !self.mgr.room_order(account).await.is_empty();
        let lines = spaces::tree(&rooms, &closed, &search);
        let mut parts: Vec<spaces::Section> = lines.iter().map(|l| l.section).collect();
        parts.dedup();
        let headings = search.is_empty() && parts.len() > 1;
        let mut last = None;
        let mut rows: Vec<RoomRowData> = Vec::new();
        for line in lines {
            if headings && last != Some(line.section) {
                last = Some(line.section);
                rows.push(RoomRowData {
                    header: true,
                    section: line.section,
                    parent: None,
                    depth: 0,
                    space: false,
                    open: false,
                    pinned: false,
                    id: format!("§{}", line.section.title()),
                    name: line.section.title().to_uppercase(),
                    invite: false,
                    avatar: None,
                    preview: String::new(),
                    time: String::new(),
                    unread: 0,
                    quiet: 0,
                    encrypted: false,
                });
            }
            let (section, parent) = (line.section, line.parent.map(ToString::to_string));
            rows.push({
                let r = line.room;
                if r.is_space {
                    RoomRowData {
                        header: false,
                        section,
                        parent,
                        depth: line.depth,
                        space: true,
                        open: line.open,
                        pinned: r.pinned,
                        id: r.room_id.to_string(),
                        name: r.name.clone(),
                        invite: false,
                        avatar: r.avatar.clone(),
                        preview: match line.rooms {
                            1 => "1 room".into(),
                            n => format!("{n} rooms"),
                        },
                        time: String::new(),
                        unread: line.unread,
                        quiet: 0,
                        encrypted: false,
                    }
                } else {
                let preview = r
                    .latest
                    .as_ref()
                    .map(|l| {
                        if timeline::is_undecryptable(&l.body) {
                            "Encrypted message".to_owned()
                        } else {
                            format!("{}: {}", l.sender_label(), first_line(&l.body))
                        }
                    })
                    .unwrap_or_else(|| if r.encrypted { "Encrypted room".into() } else { String::new() });
                let read = room.as_ref() == Some(&r.room_id) || cleared.contains_key(&(account, r.room_id.clone()));
                RoomRowData {
                    header: false,
                    section,
                    parent,
                    depth: line.depth,
                    space: false,
                    open: false,
                    pinned: r.pinned,
                    id: r.room_id.to_string(),
                    name: r.name.clone(),
                    invite: r.invite,
                    avatar: r.avatar.clone(),
                    preview,
                    time: r.latest.as_ref().map(|l| fmt_when(l.ts)).unwrap_or_default(),
                    unread: if read { 0 } else { r.unread }.max(fresh.get(&(account, r.room_id.clone())).map_or(0, |f| f.len() as u64)),
                    quiet: if read { 0 } else { r.unread_messages },
                    encrypted: r.encrypted,
                }
                }
            });
        }
        self.st.lock().unwrap().room_shapes =
            rows.iter().map(|r| RoomShape { id: r.id.clone(), header: r.header, space: r.space, section: r.section, parent: r.parent.clone() }).collect();
        let (room_id, room_name, topic, invite) = match (current, previewing) {
            (Some(r), _) => (r.room_id.to_string(), r.name, r.topic.unwrap_or_default(), r.invite),
            (None, Some(p)) => (p.room_id.to_string(), p.name, p.topic.unwrap_or_default(), false),
            (None, None) => Default::default(),
        };
        let px = self.avatars.clone();
        self.ui(move |u| {
            ui::with(|m| {
                let items: Vec<RoomItem> = rows
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.name);
                        RoomItem {
                            id: s(&r.id),
                            name: s(&r.name),
                            invite: r.invite,
                            initial,
                            hue,
                            avatar: m.avatar(&r.avatar, &px),
                            preview: s(&r.preview),
                            time: s(&r.time),
                            unread: r.unread.min(999) as i32,
                            quiet: r.quiet.min(999) as i32,
                            encrypted: r.encrypted,
                            pinned: r.pinned,
                            depth: r.depth as i32,
                            space: r.space,
                            open: r.open,
                            header: r.header,
                        }
                    })
                    .collect();
                ui::sync_rows(&m.rooms, items, |a, b| a.id == b.id);
            });
            u.set_rooms_ordered(ordered);
            u.set_loading_rooms(!synced);
            u.set_current_room(s(room_id));
            u.set_current_invite(invite);
            u.set_current_room_name(s(room_name));
            u.set_current_room_topic(s(first_line(&topic)));
            u.set_current_room_topic_full(s(&topic));
        });
    }

    // ---- messages ----
}

/// What's said about accounts that didn't load (user id and why), if any.
fn problem_text(missing: &[(&str, &str)]) -> Option<String> {
    let (user, why) = missing.first()?;
    let more = match missing.len() - 1 {
        0 => String::new(),
        1 => " (and 1 more account)".to_owned(),
        n => format!(" (and {n} more accounts)"),
    };
    Some(format!("{user} didn't load{more}: {why}"))
}

#[cfg(test)]
mod tests {
    use super::problem_text;

    #[test]
    fn accounts_that_did_not_load_are_named() {
        assert_eq!(problem_text(&[]), None);
        assert_eq!(problem_text(&[("@a:x", "disk full")]).unwrap(), "@a:x didn't load: disk full");
        assert_eq!(problem_text(&[("@a:x", "disk full"), ("@b:x", "no")]).unwrap(), "@a:x didn't load (and 1 more account): disk full");
        assert!(problem_text(&[("a", "w"), ("b", "w"), ("c", "w")]).unwrap().contains("2 more accounts"));
    }
}
