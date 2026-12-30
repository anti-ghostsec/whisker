//! Secure rooms end to end against a real server: two new accounts, a room
//! with the post-quantum lock and a hidden name. The first message is sent
//! before the other has joined (so before its key is known); it must still
//! reach them, as must the hidden name. Run by hand against a throwaway
//! server that hands out accounts with a registration token:
//!
//! WHISKER_LIVE_HS=http://127.0.0.1:6167 WHISKER_LIVE_TOKEN=… \
//!   cargo test -p whisker-core --test secure_live -- --ignored --nocapture --test-threads=1
//!
//! One at a time: each ends by locking everything, which forgets what the
//! whole process knows of secure rooms.

#![recursion_limit = "256"]

use std::time::Duration;
use whisker_core::{AccountKind, AccountManager, LoginRequest};

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    for _ in 0..120 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn first_message_and_hidden_name_reach_those_invited() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("whisker-secure-{}", whisker_core::vault::random_secret()));
    let mgr = AccountManager::new(&dir);
    let vault = mgr.create_vault("secure live test").await.unwrap();
    let tag = &whisker_core::vault::random_secret()[..8];
    let mut ids = Vec::new();
    for who in ["alice", "bob"] {
        let name = format!("{who}{tag}");
        let id = mgr
            .login(LoginRequest { vault: &vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None })
            .await
            .unwrap();
        ids.push(id);
    }
    let a = mgr.client(ids[0]).await.unwrap();
    let b = mgr.client(ids[1]).await.unwrap();
    for c in [&a, &b] {
        assert!(whisker_core::verify::ensure_identity(c, Some("a long test password")).await.unwrap());
    }
    let bob = b.user_id().unwrap().to_owned();

    let room = whisker_core::rooms::create_room(
        &a,
        whisker_core::rooms::NewRoom {
            name: "Hidden name".into(),
            topic: "Hidden topic".into(),
            public: false,
            alias: String::new(),
            encrypted: true,
            invite: vec![bob.clone()],
            secure: whisker_core::secure::Kind { pq: true, hidden_state: true },
            direct: false,
            space: false,
        },
    )
    .await
    .unwrap();
    // Sent while Bob is only invited: his key isn't known yet.
    let first = whisker_core::timeline::send_text(&room, "the first message", None, &[]).await.unwrap();
    eprintln!("sent {first} before bob joined");

    until("bob's invitation", || async { b.get_room(room.room_id()).is_some() }).await;
    b.join_room_by_id(room.room_id()).await.unwrap();
    let theirs = b.get_room(room.room_id()).unwrap();
    whisker_core::secure::announce(&theirs).await.unwrap();

    until("bob to read the first message", || {
        let theirs = theirs.clone();
        let first = first.clone();
        async move {
            let Ok(ev) = theirs.event(&first, None).await else { return false };
            match whisker_core::secure::opened(&theirs, &ev).await {
                Ok(raw) => raw.json().get().contains("the first message"),
                Err(e) => {
                    eprintln!("not yet: {e:#}");
                    false
                }
            }
        }
    })
    .await;
    eprintln!("bob read the first message");

    until("bob to see the hidden name", || {
        let theirs = theirs.clone();
        async move {
            whisker_core::secure::repair_all_hidden_state(&theirs.client()).await;
            theirs.name().as_deref() == Some("Hidden name")
        }
    })
    .await;
    eprintln!("bob sees the hidden name");

    // A message sent without the lock by choice is still read, as such.
    whisker_core::secure::set_lock_off(room.own_user_id(), room.room_id(), true);
    let open = whisker_core::timeline::send_text(&room, "an open message", None, &[]).await.unwrap();
    until("bob to read the open message", || {
        let theirs = theirs.clone();
        let open = open.clone();
        async move {
            let Ok(ev) = theirs.event(&open, None).await else { return false };
            matches!(whisker_core::secure::opened(&theirs, &ev).await, Ok(raw) if raw.json().get().contains("an open message"))
        }
    })
    .await;
    eprintln!("bob read the open message");
    mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Moving an ordinary encrypted room to one with the lock: a new room with
/// its name, everyone invited, and a notice in the old one.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_room_moves_to_the_lock() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("whisker-move-{}", whisker_core::vault::random_secret()));
    let mgr = AccountManager::new(&dir);
    let vault = mgr.create_vault("secure live test").await.unwrap();
    let tag = &whisker_core::vault::random_secret()[..8];
    let mut ids = Vec::new();
    for who in ["carol", "dave"] {
        let name = format!("{who}{tag}");
        ids.push(mgr.login(LoginRequest { vault: &vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap());
    }
    let a = mgr.client(ids[0]).await.unwrap();
    let b = mgr.client(ids[1]).await.unwrap();
    let dave = b.user_id().unwrap().to_owned();
    let old = whisker_core::rooms::create_room(&a, whisker_core::rooms::NewRoom { name: "Plain room".into(), topic: "t".into(), public: false, alias: String::new(), encrypted: true, invite: vec![dave.clone()], secure: Default::default(), direct: false, space: false }).await.unwrap();
    until("dave's invitation", || async { b.get_room(old.room_id()).is_some() }).await;
    b.join_room_by_id(old.room_id()).await.unwrap();
    until("dave to show as joined", || {
        let old = old.clone();
        let dave = dave.clone();
        async move {
            let _ = old.sync_members().await;
            matches!(old.get_member_no_sync(&dave).await, Ok(Some(m)) if *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Join)
        }
    })
    .await;
    // Dave isn't an admin there: he can't move everyone.
    let theirs = b.get_room(old.room_id()).unwrap();
    assert!(!whisker_core::rooms::can_move_to_pq(&theirs).await);
    assert!(whisker_core::rooms::move_to_pq(&b, &theirs).await.is_err());
    until("carol's own power level", || {
        let old = old.clone();
        async move { whisker_core::rooms::can_move_to_pq(&old).await }
    })
    .await;
    let new = whisker_core::rooms::move_to_pq(&a, &old).await.unwrap();
    assert!(whisker_core::secure::kind(&new).await.pq);
    until("dave's invitation to the new room", || async { b.get_room(new.room_id()).is_some_and(|r| r.state() == matrix_sdk::RoomState::Invited) }).await;
    eprintln!("moved to {} and dave was invited", new.room_id());
    mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A space is made, a room added to it and taken out again.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn spaces_are_made_and_filled() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("whisker-space-{}", whisker_core::vault::random_secret()));
    let mgr = AccountManager::new(&dir);
    let vault = mgr.create_vault("secure live test").await.unwrap();
    let name = format!("erin{}", &whisker_core::vault::random_secret()[..8]);
    let id = mgr.login(LoginRequest { vault: &vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let c = mgr.client(id).await.unwrap();
    let new = |name: &str, space: bool| whisker_core::rooms::NewRoom { name: name.into(), topic: String::new(), public: false, alias: String::new(), encrypted: !space, invite: Vec::new(), secure: Default::default(), direct: false, space };
    let space = whisker_core::rooms::create_room(&c, new("A space", true)).await.unwrap();
    let room = whisker_core::rooms::create_room(&c, new("A room", false)).await.unwrap();
    until("the space to be one", || async { whisker_core::timeline::is_space(&space) }).await;
    whisker_core::rooms::set_space_child(&c, &space, room.room_id(), true).await.unwrap();
    until("the room in the space", || async { whisker_core::timeline::read_space_children(&space).await.contains(&room.room_id().to_owned()) }).await;
    whisker_core::rooms::set_space_child(&c, &space, room.room_id(), false).await.unwrap();
    until("the room out of the space", || async { !whisker_core::timeline::read_space_children(&space).await.contains(&room.room_id().to_owned()) }).await;
    eprintln!("space made, room added and taken out");
    mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A message sent from one of your devices reaches your other one: first
/// while the second isn't verified (shows why it gets no key), then after
/// it's verified with the recovery key.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn own_second_device_gets_keys() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-own-{}", whisker_core::vault::random_secret()));
    let name = format!("fay{}", &whisker_core::vault::random_secret()[..8]);
    let pc_mgr = AccountManager::new(base.join("pc"));
    let pc_vault = pc_mgr.create_vault("pc vault pass").await.unwrap();
    let pc_id = pc_mgr.login(LoginRequest { vault: &pc_vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let pc = pc_mgr.client(pc_id).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&pc, Some("a long test password")).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&pc).await.unwrap().expect("a recovery key");
    let room = whisker_core::rooms::create_room(&pc, whisker_core::rooms::NewRoom { name: "Notes".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: Vec::new(), secure: Default::default(), direct: false, space: false }).await.unwrap();

    let phone_mgr = AccountManager::new(base.join("phone"));
    let phone_vault = phone_mgr.create_vault("phone vault pass").await.unwrap();
    let phone_id = phone_mgr.login(LoginRequest { vault: &phone_vault, register: false, token: None, homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let phone = phone_mgr.client(phone_id).await.unwrap();
    let _ = whisker_core::verify::ensure_identity(&phone, Some("a long test password")).await;
    until("the phone to see the room", || async { phone.get_room(room.room_id()).is_some() }).await;

    let read = |id: matrix_sdk::ruma::OwnedEventId| {
        let phone = phone.clone();
        let rid = room.room_id().to_owned();
        async move {
            let r = phone.get_room(&rid)?;
            let ev = r.event(&id, None).await.ok()?;
            Some(match ev.kind {
                matrix_sdk::deserialized_responses::TimelineEventKind::Decrypted(_) => "read".to_owned(),
                matrix_sdk::deserialized_responses::TimelineEventKind::UnableToDecrypt { utd_info, .. } => whisker_core::timeline::undecryptable_reason(&utd_info.reason),
                _ => "plain".to_owned(),
            })
        }
    };
    let first = whisker_core::timeline::send_text(&room, "sent to an unverified phone", None, &[]).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    eprintln!("unverified phone: {:?}", read(first.clone()).await);

    phone.encryption().recovery().recover(&key).await.unwrap();
    eprintln!("phone after recovery: own session {}", whisker_core::verify::own_session(&phone).await);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let second = whisker_core::timeline::send_text(&room, "sent to a verified phone", None, &[]).await.unwrap();
    let mut got = None;
    for _ in 0..20 {
        got = read(second.clone()).await;
        if got.as_deref() == Some("read") { break }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    eprintln!("verified phone: {got:?}; first now {:?}", read(first.clone()).await);
    assert_eq!(got.as_deref(), Some("read"));
    pc_mgr.lock_all().await;
    phone_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// The padlock in a room made without the lock: messages go sealed, the
/// other member's Whisker says its key on seeing the sender's and reads
/// them, and the room stays an ordinary one (unsealed messages still show).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn sealing_in_an_ordinary_room() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("whisker-seal-{}", whisker_core::vault::random_secret()));
    let mgr = AccountManager::new(&dir);
    let vault = mgr.create_vault("secure live test").await.unwrap();
    let tag = &whisker_core::vault::random_secret()[..8];
    let mut ids = Vec::new();
    for who in ["erin", "frank"] {
        let name = format!("{who}{tag}");
        ids.push(mgr.login(LoginRequest { vault: &vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap());
    }
    let a = mgr.client(ids[0]).await.unwrap();
    let b = mgr.client(ids[1]).await.unwrap();
    for c in [&a, &b] {
        assert!(whisker_core::verify::ensure_identity(c, Some("a long test password")).await.unwrap());
    }
    let frank = b.user_id().unwrap().to_owned();
    let room = whisker_core::rooms::create_room(
        &a,
        whisker_core::rooms::NewRoom { name: "Ordinary".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: vec![frank.clone()], secure: Default::default(), direct: false, space: false },
    )
    .await
    .unwrap();
    until("frank's invitation", || async { b.get_room(room.room_id()).is_some() }).await;
    b.join_room_by_id(room.room_id()).await.unwrap();
    let theirs = b.get_room(room.room_id()).unwrap();
    until("frank to be in the room", || {
        let room = room.clone();
        let frank = frank.clone();
        async move { room.get_member_no_sync(&frank).await.ok().flatten().is_some_and(|m| *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Join) }
    })
    .await;

    assert!(!whisker_core::secure::lock_on(&room));
    whisker_core::secure::set_lock_on(&room, true).unwrap();
    assert!(whisker_core::secure::lock_on(&room));
    let sealed = whisker_core::timeline::send_text(&room, "sealed in an ordinary room", None, &[]).await.unwrap();
    until("frank to read the sealed message", || {
        let theirs = theirs.clone();
        let sealed = sealed.clone();
        async move {
            let Ok(ev) = theirs.event(&sealed, None).await else { return false };
            assert!(ev.raw().json().get().contains("org.whisker.pq.message") || ev.raw().json().get().contains("m.room.encrypted"));
            match whisker_core::secure::opened(&theirs, &ev).await {
                Ok(raw) => raw.json().get().contains("sealed in an ordinary room"),
                Err(e) => {
                    eprintln!("not yet: {e:#}");
                    false
                }
            }
        }
    })
    .await;
    assert!(whisker_core::secure::was_sealed(&sealed), "an opened sealed message is marked");
    eprintln!("frank read the sealed message");
    // The secret went to Frank's device directly: nothing of the lock's
    // housekeeping is in the room for others to see or count as unread.
    let page = room.messages(matrix_sdk::room::MessagesOptions::backward()).await.unwrap();
    for ev in &page.chunk {
        let ty = ev.raw().get_field::<String>("type").ok().flatten().unwrap_or_default();
        assert!(ty != "org.whisker.pq.keys" && ty != "org.whisker.pq.device", "housekeeping in the room: {ty}");
    }

    // Still an ordinary room: Frank's padlock is off, his message goes as
    // it is, and Erin's Whisker shows it.
    assert!(!whisker_core::secure::kind(&theirs).await.pq);
    assert!(!whisker_core::secure::lock_on(&theirs));
    let plain = whisker_core::timeline::send_text(&theirs, "an ordinary reply", None, &[]).await.unwrap();
    until("erin to read the ordinary reply", || {
        let room = room.clone();
        let plain = plain.clone();
        async move {
            let Ok(ev) = room.event(&plain, None).await else { return false };
            matches!(whisker_core::secure::opened(&room, &ev).await, Ok(raw) if raw.json().get().contains("an ordinary reply"))
        }
    })
    .await;
    assert!(!whisker_core::secure::was_sealed(&plain));
    // Turned off: Erin's next message goes as it is.
    whisker_core::secure::set_lock_on(&room, false).unwrap();
    let open = whisker_core::timeline::send_text(&room, "open again", None, &[]).await.unwrap();
    until("frank to read the open message", || {
        let theirs = theirs.clone();
        let open = open.clone();
        async move {
            let Ok(ev) = theirs.event(&open, None).await else { return false };
            matches!(whisker_core::secure::opened(&theirs, &ev).await, Ok(raw) if raw.json().get().contains("open again"))
        }
    })
    .await;
    assert!(!whisker_core::secure::was_sealed(&open));
    mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Published keys: devices that are offline, and never opened the room,
/// still get its secret when it's made. The sender's other device (the
/// "phone", verified with the recovery key) and another person (Gus) each
/// publish their key and go offline; the PC makes a room with the lock,
/// invites Gus, sends, and goes offline itself. Both then come back and
/// read the message, with nobody there to hand them anything.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn published_keys_reach_offline_devices() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-pub-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let (name, gus_name) = (format!("hal{tag}"), format!("gus{tag}"));
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String, register: bool| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register, token: register.then_some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };

    // The PC: an identity and a recovery key.
    let pc_mgr = AccountManager::new(base.join("pc"));
    let pc_vault = pc_mgr.create_vault("pc vault pass").await.unwrap();
    let pc = pc_mgr.client(login(&pc_mgr, pc_vault, name.clone(), true).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&pc, Some("a long test password")).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&pc).await.unwrap().expect("a recovery key");

    // The phone: verified, publishes, goes offline.
    let phone_mgr = AccountManager::new(base.join("phone"));
    let phone_vault = phone_mgr.create_vault("phone vault pass").await.unwrap();
    // (A second vault stays open while one's away: locking the last one
    // forgets the secure rooms' keys of the whole process, the PC's too.)
    phone_mgr.create_vault("spare vault pass").await.unwrap();
    let phone_id = login(&phone_mgr, phone_vault.clone(), name.clone(), false).await;
    let phone = phone_mgr.client(phone_id).await.unwrap();
    let _ = whisker_core::verify::ensure_identity(&phone, Some("a long test password")).await;
    // As the app does it: the account's post-quantum identity comes too,
    // and the phone's key is published signed by it.
    phone_mgr.recover(phone_id, &key).await.unwrap();
    // Right after signing in, before the phone's keys were surely up.
    assert_eq!(whisker_core::verify::own_session(&phone).await, 2, "the recovery key verified it");
    assert!(!whisker_core::secure::publish(&phone).await.unwrap(), "published once is enough");
    let phone_device = phone.device_id().unwrap().to_owned();
    drop(phone);
    phone_mgr.lock_vault(&phone_vault).await;

    // Gus: another person, publishes, goes offline.
    let gus_mgr = AccountManager::new(base.join("gus"));
    let gus_vault = gus_mgr.create_vault("gus vault pass").await.unwrap();
    gus_mgr.create_vault("spare vault pass").await.unwrap();
    let gus = gus_mgr.client(login(&gus_mgr, gus_vault.clone(), gus_name.clone(), true).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&gus, Some("a long test password")).await.unwrap());
    // (Signing in publishes it too, a second later: whichever came first.)
    whisker_core::secure::publish(&gus).await.unwrap();
    assert!(!whisker_core::secure::publish(&gus).await.unwrap(), "it's there");
    let gus_id = gus.user_id().unwrap().to_owned();
    drop(gus);
    gus_mgr.lock_vault(&gus_vault).await;

    // The PC has seen the phone's signature on its device (as it would
    // have long before a real message), and Gus's identity.
    until("the PC to see the phone verified", || {
        let pc = pc.clone();
        let (user, device) = (pc.user_id().unwrap().to_owned(), phone_device.clone());
        async move { pc.encryption().request_user_identity(&user).await.is_ok() && pc.encryption().get_device(&user, &device).await.ok().flatten().is_some_and(|d| d.is_cross_signed_by_owner()) }
    })
    .await;
    // The PC makes the room and sends while both are away.
    let room = whisker_core::rooms::create_room(
        &pc,
        whisker_core::rooms::NewRoom { name: "Away".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: vec![gus_id.clone()], secure: whisker_core::secure::Kind { pq: true, hidden_state: false }, direct: false, space: false },
    )
    .await
    .unwrap();
    let msg = whisker_core::timeline::send_text(&room, "read me while I'm away", None, &[]).await.unwrap();
    let room_id = room.room_id().to_owned();
    drop(room);
    drop(pc);
    pc_mgr.lock_all().await;
    eprintln!("sent {msg}; the PC is offline");

    // The phone comes back and reads it.
    phone_mgr.unlock("phone vault pass").await.unwrap();
    let phone = phone_mgr.client(phone_mgr.accounts().await[0].id).await.unwrap();
    assert_eq!(phone.device_id(), Some(&*phone_device));
    until("the phone to read the message", || {
        let phone = phone.clone();
        let (room_id, msg) = (room_id.clone(), msg.clone());
        async move {
            let Some(r) = phone.get_room(&room_id) else { return false };
            let Ok(ev) = r.event(&msg, None).await else { return false };
            match whisker_core::secure::opened(&r, &ev).await {
                Ok(raw) => raw.json().get().contains("read me while I'm away"),
                Err(e) => {
                    eprintln!("phone, not yet: {e:#}");
                    false
                }
            }
        }
    })
    .await;
    eprintln!("the phone read it");

    // Gus comes back, joins, and reads it.
    gus_mgr.unlock("gus vault pass").await.unwrap();
    let gus = gus_mgr.client(gus_mgr.accounts().await[0].id).await.unwrap();
    until("gus's invitation", || async { gus.get_room(&room_id).is_some() }).await;
    gus.join_room_by_id(&room_id).await.unwrap();
    until("gus to read the message", || {
        let gus = gus.clone();
        let (room_id, msg) = (room_id.clone(), msg.clone());
        async move {
            let Some(r) = gus.get_room(&room_id) else { return false };
            let Ok(ev) = r.event(&msg, None).await else { return false };
            match whisker_core::secure::opened(&r, &ev).await {
                Ok(raw) => raw.json().get().contains("read me while I'm away"),
                Err(e) => {
                    eprintln!("gus, not yet: {e:#}");
                    false
                }
            }
        }
    })
    .await;
    eprintln!("gus read it");

    // A published key that isn't the one its device signed is refused.
    let gus_device = gus.device_id().unwrap().to_string();
    assert_eq!(whisker_core::secure::published_devices(&gus, &gus_id).await, vec![gus_device.clone()]);
    let field = matrix_sdk::ruma::api::client::profile::ProfileFieldName::from(whisker_core::secure::PUBLISHED_FIELD);
    let mut map = gus.account().fetch_profile_field_of(gus_id.clone(), field).await.unwrap().unwrap().value().into_owned();
    let k = map[&gus_device]["key"].as_str().unwrap().to_owned();
    let forged = format!("{}{}", if k.starts_with('A') { "B" } else { "A" }, &k[1..]);
    map[&gus_device]["key"] = forged.into();
    gus.account().set_profile_field(matrix_sdk::ruma::api::client::profile::ProfileFieldValue::new(whisker_core::secure::PUBLISHED_FIELD, map).unwrap()).await.unwrap();
    whisker_core::secure::forget_published(&gus_id);
    assert!(whisker_core::secure::published_devices(&gus, &gus_id).await.is_empty(), "a forged key was taken");
    // Publishing again puts the real one back.
    assert!(whisker_core::secure::publish(&gus).await.unwrap());
    whisker_core::secure::forget_published(&gus_id);
    assert_eq!(whisker_core::secure::published_devices(&gus, &gus_id).await, vec![gus_device]);
    phone_mgr.lock_all().await;
    gus_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// A copy of a room secret that never arrived (a device locked away, a
/// to-device message lost) is asked for, and sent again by its maker.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_lost_secret_is_asked_for() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-ask-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register: true, token: Some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };
    let amy_mgr = AccountManager::new(base.join("amy"));
    let amy_vault = amy_mgr.create_vault("amy vault pass").await.unwrap();
    let amy = amy_mgr.client(login(&amy_mgr, amy_vault, format!("amy{tag}")).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&amy, Some("a long test password")).await.unwrap());
    let bo_mgr = AccountManager::new(base.join("bo"));
    let bo_vault = bo_mgr.create_vault("bo vault pass").await.unwrap();
    let bo = bo_mgr.client(login(&bo_mgr, bo_vault, format!("bo{tag}")).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&bo, Some("a long test password")).await.unwrap());
    let room = whisker_core::rooms::create_room(
        &amy,
        whisker_core::rooms::NewRoom { name: "Lost".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: vec![bo.user_id().unwrap().to_owned()], secure: whisker_core::secure::Kind { pq: true, hidden_state: false }, direct: true, space: false },
    )
    .await
    .unwrap();
    let room_id = room.room_id().to_owned();
    until("bo's invitation", || async { bo.get_room(&room_id).is_some() }).await;
    bo.join_room_by_id(&room_id).await.unwrap();
    let opens = |id: matrix_sdk::ruma::OwnedEventId, text: &'static str| {
        let (bo, room_id) = (bo.clone(), room_id.clone());
        async move {
            let Some(r) = bo.get_room(&room_id) else { return false };
            let Ok(ev) = r.event(&id, None).await else { return false };
            whisker_core::secure::opened(&r, &ev).await.is_ok_and(|raw| raw.json().get().contains(text))
        }
    };
    let msg = whisker_core::timeline::send_text(&room, "lost and found", None, &[]).await.unwrap();
    until("bo to read it", || opens(msg.clone(), "lost and found")).await;
    let amy_id = amy.user_id().unwrap().to_string();
    whisker_core::secure::lose_secrets_from(&bo, &room_id, &amy_id);
    assert!(!opens(msg.clone(), "lost and found").await, "the secret wasn't forgotten");
    until("bo to get it again", || opens(msg.clone(), "lost and found")).await;
    eprintln!("bo asked and got it again");
    amy_mgr.lock_all().await;
    bo_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// A lost room secret is asked for while its maker is offline: it comes
/// once the maker is back, with nobody doing anything.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_secret_lost_while_its_maker_is_away_comes_back() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-ask-away-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register: true, token: Some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };
    let amy_mgr = AccountManager::new(base.join("amy"));
    let amy_vault = amy_mgr.create_vault("amy vault pass").await.unwrap();
    // A second vault stays open: locking the last one forgets the secure
    // rooms' keys of the whole process, bo's too here.
    amy_mgr.create_vault("amy spare pass").await.unwrap();
    let amy = amy_mgr.client(login(&amy_mgr, amy_vault.clone(), format!("amy{tag}")).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&amy, Some("a long test password")).await.unwrap());
    let bo_mgr = AccountManager::new(base.join("bo"));
    let bo_vault = bo_mgr.create_vault("bo vault pass").await.unwrap();
    let bo = bo_mgr.client(login(&bo_mgr, bo_vault, format!("bo{tag}")).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&bo, Some("a long test password")).await.unwrap());
    let room = whisker_core::rooms::create_room(
        &amy,
        whisker_core::rooms::NewRoom { name: "Lost".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: vec![bo.user_id().unwrap().to_owned()], secure: whisker_core::secure::Kind { pq: true, hidden_state: false }, direct: true, space: false },
    )
    .await
    .unwrap();
    let room_id = room.room_id().to_owned();
    until("bo's invitation", || async { bo.get_room(&room_id).is_some() }).await;
    bo.join_room_by_id(&room_id).await.unwrap();
    let opens = |id: matrix_sdk::ruma::OwnedEventId, text: &'static str| {
        let (bo, room_id) = (bo.clone(), room_id.clone());
        async move {
            let Some(r) = bo.get_room(&room_id) else { return false };
            let Ok(ev) = r.event(&id, None).await else { return false };
            whisker_core::secure::opened(&r, &ev).await.is_ok_and(|raw| raw.json().get().contains(text))
        }
    };
    let msg = whisker_core::timeline::send_text(&room, "lost and found", None, &[]).await.unwrap();
    until("bo to read it", || opens(msg.clone(), "lost and found")).await;
    let amy_id = amy.user_id().unwrap().to_string();
    whisker_core::secure::lose_secrets_from(&bo, &room_id, &amy_id);
    assert!(!opens(msg.clone(), "lost and found").await, "the secret wasn't forgotten");
    // Amy goes offline before bo asks (15 seconds on).
    drop(room);
    drop(amy);
    amy_mgr.lock_vault(&amy_vault).await;
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert!(!opens(msg.clone(), "lost and found").await, "nobody was there to send it");
    amy_mgr.unlock("amy vault pass").await.unwrap();
    until("bo to get it again", || opens(msg.clone(), "lost and found")).await;
    eprintln!("bo asked and got it again");
    amy_mgr.lock_all().await;
    bo_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// The reader's published key can't be fetched (their server doesn't hand
/// out the profile field), and it isn't said in the room either, since
/// publishing worked. Finding nothing there, the sender asks the reader's
/// devices for their keys directly, and its messages reach the reader.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_key_the_profile_cant_give_comes_with_the_request() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-offer-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register: true, token: Some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };
    let tod_mgr = AccountManager::new(base.join("tod"));
    let tod_vault = tod_mgr.create_vault("tod vault pass").await.unwrap();
    let tod = tod_mgr.client(login(&tod_mgr, tod_vault, format!("tod{tag}")).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&tod, Some("a long test password")).await.unwrap());
    let gh_mgr = AccountManager::new(base.join("gh"));
    let gh_vault = gh_mgr.create_vault("gh vault pass").await.unwrap();
    let gh = gh_mgr.client(login(&gh_mgr, gh_vault, format!("gh{tag}")).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&gh, Some("a long test password")).await.unwrap());
    let gh_id = gh.user_id().unwrap().to_owned();

    let room = whisker_core::rooms::create_room(
        &tod,
        whisker_core::rooms::NewRoom { name: "Offer".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: vec![gh_id.clone()], secure: whisker_core::secure::Kind { pq: true, hidden_state: false }, direct: true, space: false },
    )
    .await
    .unwrap();
    let room_id = room.room_id().to_owned();
    until("gh's invitation", || async { gh.get_room(&room_id).is_some() }).await;
    gh.join_room_by_id(&room_id).await.unwrap();
    until("tod to see gh joined", || {
        let (room, gh_id) = (room.clone(), gh_id.clone());
        async move { room.get_member_no_sync(&gh_id).await.ok().flatten().is_some_and(|m| *m.membership() == matrix_sdk::ruma::events::room::member::MembershipState::Join) }
    })
    .await;
    // Published (so never said in the room), then gone from the profile,
    // as when the sender's server can't fetch it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let field = matrix_sdk::ruma::api::client::profile::ProfileFieldValue::new("org.whisker.pq.devices", serde_json::json!({})).unwrap();
    gh.account().set_profile_field(field).await.unwrap();
    whisker_core::secure::forget_published(&gh_id);
    let opens = |id: matrix_sdk::ruma::OwnedEventId, text: &'static str| {
        let (gh, room_id) = (gh.clone(), room_id.clone());
        async move {
            let Some(r) = gh.get_room(&room_id) else { return false };
            let Ok(ev) = r.event(&id, None).await else { return false };
            whisker_core::secure::opened(&r, &ev).await.is_ok_and(|raw| raw.json().get().contains(text))
        }
    };
    // The sender's room info says who's left out, and why.
    let left = whisker_core::secure::left_out(&room).await.unwrap();
    eprintln!("left out: {left:?}");
    assert!(left.iter().any(|(u, _, why)| *u == gh_id.as_str() && why.contains("hasn't reached you")), "{left:?}");
    // Looking found nothing in gh's profile, so tod asked gh's devices for
    // their keys directly, before sending anything.
    until("tod to get gh's key by asking gh", || {
        let room = room.clone();
        async move { whisker_core::secure::left_out(&room).await.is_ok_and(|l| l.is_empty()) }
    })
    .await;
    eprintln!("tod asked gh for its key and got it");
    let first = whisker_core::timeline::send_text(&room, "can you see this", None, &[]).await.unwrap();
    until("gh to read the first message", || opens(first.clone(), "can you see this")).await;
    let second = whisker_core::timeline::send_text(&room, "and this one", None, &[]).await.unwrap();
    for _ in 0..20 {
        if opens(second.clone(), "and this one").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(opens(second.clone(), "and this one").await, "the next message still left gh out");
    eprintln!("the next message reached gh straight away");
    let left = whisker_core::secure::left_out(&room).await.unwrap();
    assert!(left.is_empty(), "still left out: {left:?}");
    tod_mgr.lock_all().await;
    gh_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
}

/// The account's post-quantum identity: made with the recovery key, taken
/// by a device that enters it, and signing each one's published key. Once
/// someone has seen it, a new device without it (as a forged one would be)
/// isn't trusted with their secrets; the devices with it are.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn the_identity_vouches_for_devices() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-id-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let name = format!("ida{tag}");
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String, register: bool| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register, token: register.then_some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };
    let pc_mgr = AccountManager::new(base.join("pc"));
    let pc_vault = pc_mgr.create_vault("pc vault pass").await.unwrap();
    let pc = pc_mgr.client(login(&pc_mgr, pc_vault, name.clone(), true).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&pc, Some("a long test password")).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&pc).await.unwrap().expect("a recovery key");
    let ida = pc.user_id().unwrap().to_owned();

    // The phone enters the recovery key: it takes the same identity.
    let phone_mgr = AccountManager::new(base.join("phone"));
    let phone_vault = phone_mgr.create_vault("phone vault pass").await.unwrap();
    let phone_id = login(&phone_mgr, phone_vault, name.clone(), false).await;
    let phone = phone_mgr.client(phone_id).await.unwrap();
    let _ = whisker_core::verify::ensure_identity(&phone, Some("a long test password")).await;
    phone_mgr.recover(phone_id, &key).await.unwrap();
    whisker_core::secure::publish(&phone).await.unwrap();

    // Someone else sees both, signed.
    let gus_mgr = AccountManager::new(base.join("gus"));
    let gus_vault = gus_mgr.create_vault("gus vault pass").await.unwrap();
    let gus = gus_mgr.client(login(&gus_mgr, gus_vault, format!("gus{tag}"), true).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&gus, Some("a long test password")).await.unwrap());
    let (pc_dev, phone_dev) = (pc.device_id().unwrap().to_string(), phone.device_id().unwrap().to_string());
    until("gus to see both devices", || {
        let (gus, ida, pc_dev, phone_dev) = (gus.clone(), ida.clone(), pc_dev.clone(), phone_dev.clone());
        async move {
            let seen = whisker_core::secure::published_devices(&gus, &ida).await;
            seen.contains(&pc_dev) && seen.contains(&phone_dev)
        }
    })
    .await;

    // A third device that never got the recovery key: not trusted.
    let new_mgr = AccountManager::new(base.join("new"));
    let new_vault = new_mgr.create_vault("new vault pass").await.unwrap();
    let new = new_mgr.client(login(&new_mgr, new_vault, name.clone(), false).await).await.unwrap();
    let _ = whisker_core::verify::ensure_identity(&new, Some("a long test password")).await;
    whisker_core::secure::publish(&new).await.unwrap();
    let new_dev = new.device_id().unwrap().to_string();
    whisker_core::secure::forget_published(&ida);
    let seen = whisker_core::secure::published_devices(&gus, &ida).await;
    eprintln!("gus sees {seen:?}; the new one is {new_dev}");
    assert!(seen.contains(&pc_dev) && seen.contains(&phone_dev), "the signed ones stay");
    assert!(!seen.contains(&new_dev), "a device without the identity was trusted");

    // Verified with emoji by the PC (as `verify` does when it's done): the
    // PC hands it the identity, and then it's trusted too.
    whisker_core::secure::share_identity(&pc, new.device_id().unwrap()).await;
    until("the new device to be trusted once handed the identity", || {
        let (gus, ida, new_dev) = (gus.clone(), ida.clone(), new_dev.clone());
        async move {
            whisker_core::secure::forget_published(&ida);
            whisker_core::secure::published_devices(&gus, &ida).await.contains(&new_dev)
        }
    })
    .await;
    eprintln!("the new device took the identity");
    for m in [pc_mgr, phone_mgr, gus_mgr, new_mgr] {
        m.lock_all().await;
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// Bookmarks reach the account's other device sealed: the server holds
/// one blob that names no room or message, a removal on one device sticks
/// on the other, and a device without the identity keeps its own.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn bookmarks_sync_sealed() {
    use whisker_core::bookmarks::{self, Bookmark, Synced};
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-bm-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let name = format!("bm{tag}");
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String, register: bool| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register, token: register.then_some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };
    let pc_mgr = AccountManager::new(base.join("pc"));
    let pc_vault = pc_mgr.create_vault("pc vault pass").await.unwrap();
    let pc = pc_mgr.client(login(&pc_mgr, pc_vault, name.clone(), true).await).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&pc, Some("a long test password")).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&pc).await.unwrap().expect("a recovery key");

    // A device that hasn't the identity yet: its bookmarks stay with it.
    let phone_mgr = AccountManager::new(base.join("phone"));
    let phone_vault = phone_mgr.create_vault("phone vault pass").await.unwrap();
    let phone_id = login(&phone_mgr, phone_vault, name.clone(), false).await;
    let phone = phone_mgr.client(phone_id).await.unwrap();
    assert_eq!(bookmarks::sync(&phone, &[]).await.unwrap(), Synced::LocalOnly);

    let mark = |event: &str| Bookmark {
        room: "!secretroom:example.org".into(),
        event: event.into(),
        room_name: "Secret plans".into(),
        sender: "@ann:example.org".into(),
        sender_name: "Ann".into(),
        text: "meet at the old mill".into(),
        media: 0,
        sent: 1,
        saved: 0,
        changed: 0,
        removed: false,
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let mut on_pc = Vec::new();
    bookmarks::add(&mut on_pc, mark("$one"), now);
    bookmarks::add(&mut on_pc, mark("$two"), now + 1);
    let Synced::Both(on_pc) = bookmarks::sync(&pc, &on_pc).await.unwrap() else { panic!("the PC has the identity") };

    // What the server holds names nothing.
    let raw = pc.account().fetch_account_data(bookmarks::EVENT_TYPE.into()).await.unwrap().expect("put on the server");
    let json = raw.json().get();
    for leak in ["secretroom", "old mill", "Secret plans", "ann", "$one"] {
        assert!(!json.contains(leak), "the server can read {leak:?}: {json}");
    }

    // The phone enters the recovery key: it reads them, and has its own one
    // (made while it couldn't sync) taken up too.
    phone_mgr.recover(phone_id, &key).await.unwrap();
    let mut on_phone = Vec::new();
    bookmarks::add(&mut on_phone, mark("$three"), now - 60_000);
    let Synced::Both(mut on_phone) = bookmarks::sync(&phone, &on_phone).await.unwrap() else { panic!("the phone has the identity now") };
    let events = |l: &[Bookmark]| bookmarks::shown(l).iter().map(|b| b.event.clone()).collect::<std::collections::BTreeSet<_>>();
    assert_eq!(events(&on_phone), ["$one", "$two", "$three"].map(String::from).into());

    // Removed on the phone: gone on the PC too, though the PC still had it.
    assert!(bookmarks::remove(&mut on_phone, "!secretroom:example.org", "$one", now + 5));
    bookmarks::sync(&phone, &on_phone).await.unwrap();
    let Synced::Both(on_pc) = bookmarks::sync(&pc, &on_pc).await.unwrap() else { panic!() };
    assert_eq!(events(&on_pc), ["$two", "$three"].map(String::from).into());
    let _ = std::fs::remove_dir_all(&base);
}

/// A room that doesn't notify (muted) still counts its unread messages:
/// the server's count stays 0 there, the app's own doesn't.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn unread_messages_count_in_muted_rooms() {
    let (Ok(hs), Ok(token)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_TOKEN")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let base = std::env::temp_dir().join(format!("whisker-unread-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let login = |mgr: &AccountManager, vault: whisker_core::VaultId, user: String| {
        let (hs, token, mgr) = (hs.clone(), token.clone(), mgr.clone());
        async move { mgr.login(LoginRequest { vault: &vault, register: true, token: Some(token.as_str()), homeserver: &hs, username: &user, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap() }
    };
    let a_mgr = AccountManager::new(base.join("a"));
    let a_vault = a_mgr.create_vault("a vault pass").await.unwrap();
    let a = a_mgr.client(login(&a_mgr, a_vault, format!("ua{tag}")).await).await.unwrap();
    let b_mgr = AccountManager::new(base.join("b"));
    let b_vault = b_mgr.create_vault("b vault pass").await.unwrap();
    let b_acc = login(&b_mgr, b_vault, format!("ub{tag}")).await;
    let b = b_mgr.client(b_acc).await.unwrap();
    let b_id = b.user_id().unwrap().to_owned();
    let room = whisker_core::rooms::create_room(
        &a,
        whisker_core::rooms::NewRoom { name: "Group".into(), topic: String::new(), public: false, alias: String::new(), encrypted: false, invite: vec![b_id.clone()], secure: whisker_core::secure::Kind { pq: false, hidden_state: false }, direct: false, space: false },
    )
    .await
    .unwrap();
    let room_id = room.room_id().to_owned();
    until("b's invitation", || async { b.get_room(&room_id).is_some() }).await;
    b.join_room_by_id(&room_id).await.unwrap();
    b.notification_settings().await.set_room_notification_mode(&room_id, matrix_sdk::notification_settings::RoomNotificationMode::Mute).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    for i in 0..3 {
        whisker_core::timeline::send_text(&room, &format!("hello {i}"), None, &[]).await.unwrap();
    }
    until("b to count 3 unread", || {
        let (b, room_id, b_id) = (b.clone(), room_id.clone(), b_id.clone());
        async move { b.get_room(&room_id).is_some() && whisker_core::unread::count(&b_id, &room_id) >= 3 }
    })
    .await;
    let r = b.get_room(&room_id).unwrap();
    eprintln!("server count {}, own count {}", r.unread_notification_counts().notification_count, whisker_core::unread::count(&b_id, &room_id));
    assert_eq!(whisker_core::secure::unread(&r), 0, "a muted room notified");
    // Read: the count goes.
    until("b's read to count", || {
        let (b_mgr, room_id) = (b_mgr.clone(), room_id.clone());
        async move { b_mgr.mark_read(b_acc, &room_id).await.is_ok() }
    })
    .await;
    until("the count to clear", || {
        let (b, room_id, b_id) = (b.clone(), room_id.clone(), b_id.clone());
        async move { b.get_room(&room_id).is_some() && whisker_core::unread::count(&b_id, &room_id) == 0 }
    })
    .await;
    a_mgr.lock_all().await;
    b_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
}
