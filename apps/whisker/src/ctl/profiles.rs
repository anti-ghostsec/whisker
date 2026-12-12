//! Other people's profiles.

use crate::*;

impl Ctl {
    /// Shows a user's profile card: name, avatar, role in this room and
    /// what we can do about them.
    pub(crate) async fn open_profile(&self, key: &RoomKey, user: OwnedUserId) {
        self.st.lock().unwrap().profile_user = Some((key.clone(), user.clone()));
        let Some(client) = self.mgr.client(key.0).await else { return };
        let Some(room) = client.get_room(&key.1) else { return };
        let me = client.user_id().map(ToOwned::to_owned);
        let (name0, avatar0) = timeline::member_profile(&room, &user).await;
        let name = name0.clone().unwrap_or_else(|| user.localpart().to_owned());
        let (initial, hue) = initial_hue(&name);
        let (uid, quick_name, is_me0) = (user.to_string(), name.clone(), me.as_ref() == Some(&user));
        self.ui(move |u| {
            // The card may already be open (opened instantly by the UI); keep its picture.
            let mut p = u.get_profile();
            if p.user_id != uid.as_str() {
                p = Profile { user_id: s(&uid), name: s(&quick_name), initial: initial.clone(), hue, ..Default::default() };
            }
            p.is_me = is_me0;
            u.set_profile(p);
            u.set_profile_loading(true);
            u.set_profile_open(true);
        });

        // Role and permissions in this room.
        let (role, can_kick, can_ban, (level_now, can_set_level, max_level)) =
            match (room.power_levels().await, &me) {
                (Ok(pl), Some(me)) => {
                    use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
                    let level: i64 = match pl.for_user(&user) {
                        UserPowerLevel::Int(i) => i.into(),
                        _ => i64::MAX,
                    };
                    // A creator (who outranks everyone) gives up to the usual admin level.
                    let mine: i64 = match pl.for_user(me) {
                        UserPowerLevel::Int(i) => i.into(),
                        _ => 100,
                    };
                    let levels = (
                        if level == i64::MAX {
                            -1
                        } else {
                            level.clamp(-1_000_000, 1_000_000) as i32
                        },
                        pl.user_can_change_user_power_level(me, &user),
                        mine.clamp(-1_000_000, 1_000_000) as i32,
                    );
                    let role = match level {
                        i64::MAX => "Creator".to_owned(),
                        100.. => "Admin".to_owned(),
                        50..=99 => "Moderator".to_owned(),
                        1..=49 => format!("Power {level}"),
                        _ => String::new(),
                    };
                    (
                        role,
                        pl.user_can_kick_user(me, &user),
                        pl.user_can_ban_user(me, &user),
                        levels,
                    )
                }
                _ => (String::new(), false, false, (0, false, 0)),
            };
        // Server profile may be newer than this room's member info.
        let (name, avatar_mxc) = match client.account().fetch_user_profile_of(&user).await {
            Ok(p) => (
                p.get_static::<matrix_sdk::ruma::profile::DisplayName>().ok().flatten().or(name0).unwrap_or(name),
                p.get_static::<matrix_sdk::ruma::profile::AvatarUrl>().ok().flatten().or(avatar0),
            ),
            Err(_) => (name0.unwrap_or(name), avatar0),
        };
        // The server's small copy; when that's too small for the card
        // (blocky at this size), the picture itself if it isn't huge.
        let bytes = match &avatar_mxc {
            Some(m) => match timeline::thumbnail(&client, m, 256).await {
                Ok(b) if !at_least(&b, 200) => match timeline::download(&client, &MediaSource::Plain(m.clone()), None).await {
                    Ok(full) if full.len() <= 8 * 1024 * 1024 => Some(full),
                    _ => Some(b),
                },
                Ok(b) => Some(b),
                Err(_) => None,
            },
            None => None,
        };
        let px = match (&avatar_mxc, bytes) {
            (Some(m), Some(b)) => {
                let (big, small) = tokio::task::spawn_blocking(move || (decode(&b, 256, 256, true), decode(&b, AVATAR_PX, AVATAR_PX, true))).await.unwrap_or((None, None));
                // The same picture next to their messages, if it hadn't loaded there.
                if let Some(small) = small {
                    let mut cache = self.avatars.lock().unwrap();
                    if !matches!(cache.get(m), Some(Some(_))) {
                        cache.insert(m.clone(), Some(small));
                        drop(cache);
                        self.loading.lock().unwrap().remove(m.as_str());
                        let c = self.clone();
                        self.spawn(async move { c.show_messages().await });
                    }
                }
                big
            }
            _ => None,
        };
        let has_dm = client.get_dm_room(&user).is_some();
        // 2 verified, 1 can be verified, 0 nothing to verify.
        let verified = if me.as_ref() == Some(&user) {
            i32::from(whisker_core::verify::own_session(&client).await)
        } else {
            match client.encryption().request_user_identity(&user).await {
                Ok(Some(i)) if i.has_verification_violation() => 3,
                Ok(Some(i)) if i.is_verified() => 2,
                Ok(Some(_)) => 1,
                _ => 0,
            }
        };
        // Their logins, verified ones first.
        let mut sessions: Vec<(String, String, bool)> = match client.encryption().get_user_devices(&user).await {
            Ok(list) => list.devices().map(|d| (d.display_name().unwrap_or("Unnamed session").to_owned(), d.device_id().to_string(), d.is_verified())).collect(),
            Err(_) => Vec::new(),
        };
        sessions.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
        let (initial, hue) = initial_hue(&name);
        let is_me = me.as_ref() == Some(&user);
        let sees_reads = self.mgr.sends_reads_to(key.0, &user).await;
        let user_id = user.to_string();
        self.ui(move |u| {
            if u.get_profile().user_id != user_id.as_str() {
                return;
            }
            u.set_profile(Profile {
                user_id: s(&user_id),
                name: s(name),
                initial,
                hue,
                avatar: px.map(Image::from_rgba8).unwrap_or_else(|| u.get_profile().avatar),
                role: s(role),
                is_me,
                can_kick,
                can_ban,
                level: level_now,
                can_set_level,
                max_level,
                has_dm,
                sees_reads,
                verified,
                sessions: ModelRc::new(VecModel::from(
                    sessions.iter().map(|(name, id, v)| SessionItem { name: s(name), id: s(id), verified: *v }).collect::<Vec<_>>(),
                )),
            });
            u.set_profile_loading(false);
        });
    }

    pub(crate) async fn profile_action(&self, action: String, user: String) {
        let Ok(user) = OwnedUserId::try_from(user) else { return };
        let Some((key, room)) = self.current_room().await else { return };
        let Some(client) = self.mgr.client(key.0).await else { return };
        let close = |c: &Self| c.ui(|u| u.set_profile_open(false));
        match action.as_str() {
            "message" => {
                close(self);
                let dm = match client.get_dm_room(&user) {
                    Some(r) => Ok(r),
                    None => {
                        self.status(format!("Starting a chat with {user}…"));
                        client.create_dm(&user).await
                    }
                };
                match dm {
                    Ok(r) => {
                        self.status("");
                        let id = r.room_id().to_string();
                        self.ui(|u| u.set_pane(2));
                        self.select_room(id).await;
                    }
                    Err(e) => self.status(format!("Couldn't start a chat: {e}")),
                }
            }
            "mention" => {
                close(self);
                let name = timeline::member_profile(&room, &user).await.0.unwrap_or_else(|| user.localpart().to_owned());
                let pill = format!("[{name}](https://matrix.to/#/{user}) ");
                self.ui(move |u| {
                    let d = u.get_draft();
                    u.set_draft(s(format!("{d}{pill}")));
                });
            }
            a if a.starts_with("level:") => {
                let Ok(level) = a["level:".len()..].parse::<i64>() else {
                    return;
                };
                let act = ModAction::SetPowerLevel {
                    user: user.clone(),
                    level,
                };
                match act.apply(&room).await {
                    Ok(()) => {
                        self.status(format!("Done: {act}"));
                        // Show the new role (and what may still be changed).
                        self.open_profile(&key, user).await;
                    }
                    Err(e) => self.status(format!("Couldn't change the role: {e}")),
                }
            }
            "kick" | "ban" => {
                close(self);
                let a = if action == "kick" {
                    ModAction::Kick { user, reason: None }
                } else {
                    ModAction::Ban { user, reason: None }
                };
                self.status(match a.apply(&room).await {
                    Ok(()) => format!("Done: {a}"),
                    Err(e) => format!("Failed: {e}"),
                });
            }
            "verify" => {
                let name = timeline::member_profile(&room, &user).await.0.unwrap_or_else(|| user.localpart().to_owned());
                let is_self = client.user_id() == Some(&*user);
                self.ui(move |u| {
                    u.set_verify_name(s(&name));
                    u.set_verify_self(is_self);
                    u.set_verify_state(s("waiting"));
                    u.set_verify_message(s(""));
                    u.set_verify_open(true);
                });
                if let Err(e) = whisker_core::verify::start(&client, &self.mgr.event_sender(), key.0, &user).await {
                    let m = format!("{e:#}");
                    self.ui(move |u| {
                        u.set_verify_state(s("cancelled"));
                        u.set_verify_message(s(m));
                    });
                }
            }
            "reads-on" | "reads-off" => {
                let on = action == "reads-on";
                if let Err(e) = self.mgr.set_sends_reads_to(key.0, &user, on).await {
                    self.status(format!("Couldn't save that: {e}"));
                    return;
                }
                let uid = user.to_string();
                self.ui(move |u| {
                    let mut p = u.get_profile();
                    if p.user_id == uid.as_str() {
                        p.sees_reads = on;
                        u.set_profile(p);
                    }
                });
                // Where it now applies, they see you're up to date right away.
                if on {
                    self.mark_read(&key).await;
                }
            }
            "ignore" => {
                close(self);
                self.status(match client.account().ignore_user(&user).await {
                    Ok(()) => format!("Blocked {user}. Their messages and typing won't show (Settings → General → Filters to unblock)."),
                    Err(e) => format!("Couldn't block: {e}"),
                });
            }
            _ => {}
        }
    }
}
