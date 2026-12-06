//! Keys survive locking and unlocking (run by hand against a throwaway
//! server, like secure_live): what came before the lock, what was sent
//! while locked and what came after are all read, across two locks, on one
//! account and between two devices of one account; a client still held
//! after the lock can't touch the stores.

#![recursion_limit = "256"]
use std::time::Duration;
use whisker_core::{AccountKind, AccountManager, LoginRequest};

async fn reads(c: &matrix_sdk::Client, room: &matrix_sdk::ruma::RoomId, id: &matrix_sdk::ruma::EventId, text: &str) -> Result<(), String> {
    let r = c.get_room(room).ok_or("no room")?;
    let ev = r.event(id, None).await.map_err(|e| format!("{e}"))?;
    if let matrix_sdk::deserialized_responses::TimelineEventKind::UnableToDecrypt { utd_info, .. } = &ev.kind {
        return Err(format!("UTD {:?}", utd_info.reason));
    }
    if ev.raw().json().get().contains(text) { Ok(()) } else { Err(format!("other: {}", ev.raw().json().get())) }
}

async fn wait_read(what: &str, c: &matrix_sdk::Client, room: &matrix_sdk::ruma::RoomId, id: &matrix_sdk::ruma::EventId, text: &str) -> bool {
    let mut last = String::new();
    for _ in 0..40 {
        match reads(c, room, id, text).await {
            Ok(()) => {
                eprintln!("OK   {what}");
                return true;
            }
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    eprintln!("FAIL {what}: {last}");
    false
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn keys_survive_a_lock() {
    let hs = std::env::var("WHISKER_LIVE_HS").unwrap();
    let token = std::env::var("WHISKER_LIVE_TOKEN").unwrap();
    let base = std::env::temp_dir().join(format!("whisker-lock-{}", whisker_core::vault::random_secret()));
    let tag = &whisker_core::vault::random_secret()[..8];
    let amgr = AccountManager::new(&base.join("a"));
    let bmgr = AccountManager::new(&base.join("b"));
    let av = amgr.create_vault("alice vault pass").await.unwrap();
    let bv = bmgr.create_vault("bob vault pass").await.unwrap();
    let aid = amgr.login(LoginRequest { vault: &av, register: true, token: Some(&token), homeserver: &hs, username: &format!("lka{tag}"), password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let bid = bmgr.login(LoginRequest { vault: &bv, register: true, token: Some(&token), homeserver: &hs, username: &format!("lkb{tag}"), password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let a = amgr.client(aid).await.unwrap();
    let b = bmgr.client(bid).await.unwrap();
    for c in [&a, &b] {
        assert!(whisker_core::verify::ensure_identity(c, Some("a long test password")).await.unwrap());
    }
    let a_user = a.user_id().unwrap().to_owned();
    let room = whisker_core::rooms::create_room(&b, whisker_core::rooms::NewRoom { name: "Lock".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: vec![a_user.clone()], secure: Default::default(), direct: false, space: false }).await.unwrap();
    let rid = room.room_id().to_owned();
    for _ in 0..60 {
        if a.get_room(&rid).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    a.join_room_by_id(&rid).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let m1 = whisker_core::timeline::send_text(&room, "message one", None, &[]).await.unwrap();
    let mut ok = wait_read("m1 before lock", &a, &rid, &m1, "message one").await;
    let zombie = a.clone();
    let keep = true;
    drop(a);
    amgr.lock_all().await;
    let zombie = if keep { Some(zombie) } else { drop(zombie); None };
    if let Some(z) = &zombie {
        let r = z.get_room(&rid).unwrap();
        eprintln!("zombie send: {:?}", whisker_core::timeline::send_text(&r, "zombie", None, &[]).await.map(|_| ()));
        eprintln!("zombie devices: {:?}", z.encryption().get_user_devices(z.user_id().unwrap()).await.map(|d| d.devices().count()));
        let mut o = matrix_sdk::room::MessagesOptions::backward();
        o.limit = 5u32.into();
        eprintln!("zombie messages: {:?}", r.messages(o).await.map(|p| p.chunk.len()));
        let run = base.join("a");
        let out = std::process::Command::new("find").arg(&run).arg("-newer").arg(base.join("a")).output().unwrap();
        eprintln!("files after zombie:\n{}", String::from_utf8_lossy(&out.stdout));
    }
    let m2 = whisker_core::timeline::send_text(&room, "message two", None, &[]).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    amgr.unlock("alice vault pass").await.unwrap();
    let a = amgr.client(aid).await.unwrap();
    if let Some(z) = &zombie {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let r = z.get_room(&rid).unwrap();
        eprintln!("zombie send after unlock: {:?}", whisker_core::timeline::send_text(&r, "zombie two", None, &[]).await.map(|_| ()));
        let mut o = matrix_sdk::room::MessagesOptions::backward();
        o.limit = 5u32.into();
        eprintln!("zombie messages after unlock: {:?}", r.messages(o).await.map(|p| p.chunk.len()));
    }
    ok &= wait_read("m1 after unlock", &a, &rid, &m1, "message one").await;
    ok &= wait_read("m2 sent while locked", &a, &rid, &m2, "message two").await;
    let m3 = whisker_core::timeline::send_text(&room, "message three", None, &[]).await.unwrap();
    ok &= wait_read("m3 after unlock", &a, &rid, &m3, "message three").await;
    // Locked and unlocked again: what came in the second run must be kept.
    drop(a);
    amgr.lock_all().await;
    amgr.unlock("alice vault pass").await.unwrap();
    let a = amgr.client(aid).await.unwrap();
    ok &= wait_read("m2 after second unlock", &a, &rid, &m2, "message two").await;
    ok &= wait_read("m3 after second unlock", &a, &rid, &m3, "message three").await;
    let ar = a.get_room(&rid).unwrap();
    match whisker_core::timeline::send_text(&ar, "message four", None, &[]).await {
        Ok(m4) => ok &= wait_read("bob reads a's m4", &b, &rid, &m4, "message four").await,
        Err(e) => {
            eprintln!("FAIL a sends: {e:#}");
            ok = false;
        }
    }
    drop((a, b, ar, room));
    amgr.lock_all().await;
    bmgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
    assert!(ok);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn own_devices_across_a_lock() {
    let hs = std::env::var("WHISKER_LIVE_HS").unwrap();
    let token = std::env::var("WHISKER_LIVE_TOKEN").unwrap();
    let base = std::env::temp_dir().join(format!("whisker-own-lock-{}", whisker_core::vault::random_secret()));
    let name = format!("own{}", &whisker_core::vault::random_secret()[..8]);
    let pc_mgr = AccountManager::new(base.join("pc"));
    let pc_vault = pc_mgr.create_vault("pc vault pass").await.unwrap();
    let pc_id = pc_mgr.login(LoginRequest { vault: &pc_vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let pc = pc_mgr.client(pc_id).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&pc, Some("a long test password")).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&pc).await.unwrap().expect("a recovery key");
    let room = whisker_core::rooms::create_room(&pc, whisker_core::rooms::NewRoom { name: "Notes".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: Vec::new(), secure: Default::default(), direct: false, space: false }).await.unwrap();
    let rid = room.room_id().to_owned();
    let phone_mgr = AccountManager::new(base.join("phone"));
    let phone_vault = phone_mgr.create_vault("phone vault pass").await.unwrap();
    let phone_id = phone_mgr.login(LoginRequest { vault: &phone_vault, register: false, token: None, homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let phone = phone_mgr.client(phone_id).await.unwrap();
    let _ = whisker_core::verify::ensure_identity(&phone, Some("a long test password")).await;
    phone.encryption().recovery().recover(&key).await.unwrap();
    eprintln!("phone own session {}", whisker_core::verify::own_session(&phone).await);
    for _ in 0..60 {
        if phone.get_room(&rid).is_some() { break }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let m1 = whisker_core::timeline::send_text(&room, "pc one", None, &[]).await.unwrap();
    let mut ok = wait_read("phone reads m1", &phone, &rid, &m1, "pc one").await;
    drop(phone);
    phone_mgr.lock_all().await;
    let m2 = whisker_core::timeline::send_text(&room, "pc two while phone locked", None, &[]).await.unwrap();
    // Locked a while, the PC going on talking (as when the other PC's
    // Whisker sits locked).
    let mut later = Vec::new();
    let locked_for: u64 = std::env::var("LOCKED_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(6);
    for i in 0..3 {
        tokio::time::sleep(Duration::from_secs(locked_for / 3)).await;
        let text = format!("pc while locked {i}");
        later.push((whisker_core::timeline::send_text(&room, &text, None, &[]).await.unwrap(), text));
    }
    phone_mgr.unlock("phone vault pass").await.unwrap();
    let phone = phone_mgr.client(phone_id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    eprintln!("phone own session after unlock {}", whisker_core::verify::own_session(&phone).await);
    ok &= wait_read("phone reads m1 after unlock", &phone, &rid, &m1, "pc one").await;
    ok &= wait_read("phone reads m2 after unlock", &phone, &rid, &m2, "pc two").await;
    for (id, text) in &later {
        ok &= wait_read(&format!("phone reads '{text}'"), &phone, &rid, id, text).await;
    }
    let pr = phone.get_room(&rid).unwrap();
    match whisker_core::timeline::send_text(&pr, "phone three", None, &[]).await {
        Ok(m3) => {
            ok &= wait_read("pc reads phone's m3", &pc, &rid, &m3, "phone three").await;
            drop((pc, room));
            pc_mgr.lock_all().await;
            pc_mgr.unlock("pc vault pass").await.unwrap();
            let pc = pc_mgr.client(pc_id).await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            eprintln!("pc own session after unlock {}", whisker_core::verify::own_session(&pc).await);
            ok &= wait_read("pc reads m3 after unlock", &pc, &rid, &m3, "phone three").await;
            let r = pc.get_room(&rid).unwrap();
            let m4 = whisker_core::timeline::send_text(&r, "pc four", None, &[]).await.unwrap();
            ok &= wait_read("phone reads pc's m4", &phone, &rid, &m4, "pc four").await;
            // The phone talks while the PC sits locked.
            drop((pc, r));
            pc_mgr.lock_all().await;
            let m5 = whisker_core::timeline::send_text(&pr, "phone five while pc locked", None, &[]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(locked_for)).await;
            let m6 = whisker_core::timeline::send_text(&pr, "phone six while pc locked", None, &[]).await.unwrap();
            pc_mgr.unlock("pc vault pass").await.unwrap();
            let pc = pc_mgr.client(pc_id).await.unwrap();
            ok &= wait_read("pc reads phone's m5 after unlock", &pc, &rid, &m5, "phone five").await;
            ok &= wait_read("pc reads phone's m6 after unlock", &pc, &rid, &m6, "phone six").await;
            let m7 = whisker_core::timeline::send_text(&pr, "phone seven", None, &[]).await.unwrap();
            ok &= wait_read("pc reads phone's m7", &pc, &rid, &m7, "phone seven").await;
            drop(pc);
        }
        Err(e) => {
            eprintln!("FAIL phone sends: {e:#}");
            ok = false;
        }
    }
    drop((phone, pr));
    pc_mgr.lock_all().await;
    phone_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
    assert!(ok);
}

/// The phone is killed (as Android does to install an update) without
/// locking, a while after its last save but right after keys moved; it
/// starts again from the vault. Can the two still read each other?
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_killed_phone_still_reads_and_is_read() {
    let hs = std::env::var("WHISKER_LIVE_HS").unwrap();
    let token = std::env::var("WHISKER_LIVE_TOKEN").unwrap();
    let base = std::env::temp_dir().join(format!("whisker-kill-{}", whisker_core::vault::random_secret()));
    let name = format!("kill{}", &whisker_core::vault::random_secret()[..8]);
    let pc_mgr = AccountManager::new(base.join("pc"));
    let pc_vault = pc_mgr.create_vault("pc vault pass").await.unwrap();
    let pc_id = pc_mgr.login(LoginRequest { vault: &pc_vault, register: true, token: Some(&token), homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let pc = pc_mgr.client(pc_id).await.unwrap();
    assert!(whisker_core::verify::ensure_identity(&pc, Some("a long test password")).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&pc).await.unwrap().expect("a recovery key");
    let room = whisker_core::rooms::create_room(&pc, whisker_core::rooms::NewRoom { name: "Notes".into(), topic: String::new(), public: false, alias: String::new(), encrypted: true, invite: Vec::new(), secure: Default::default(), direct: false, space: false }).await.unwrap();
    let rid = room.room_id().to_owned();
    let phone_dir = base.join("phone");
    let phone_mgr = AccountManager::new(&phone_dir);
    let phone_vault = phone_mgr.create_vault("phone vault pass").await.unwrap();
    let phone_id = phone_mgr.login(LoginRequest { vault: &phone_vault, register: false, token: None, homeserver: &hs, username: &name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: None, ask: None }).await.unwrap();
    let phone = phone_mgr.client(phone_id).await.unwrap();
    let _ = whisker_core::verify::ensure_identity(&phone, Some("a long test password")).await;
    phone.encryption().recovery().recover(&key).await.unwrap();
    for _ in 0..60 {
        if phone.get_room(&rid).is_some() { break }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let mut ok = true;
    let m1 = whisker_core::timeline::send_text(&room, "pc one", None, &[]).await.unwrap();
    ok &= wait_read("phone reads m1", &phone, &rid, &m1, "pc one").await;
    let pr = phone.get_room(&rid).unwrap();
    let m2 = whisker_core::timeline::send_text(&pr, "phone two", None, &[]).await.unwrap();
    ok &= wait_read("pc reads m2", &pc, &rid, &m2, "phone two").await;
    // The phone's first save is done by now (15 s after unlocking); keys
    // move again, and it's killed before the next one (2 minutes on).
    tokio::time::sleep(Duration::from_secs(20)).await;
    let m3 = whisker_core::timeline::send_text(&room, "pc three", None, &[]).await.unwrap();
    ok &= wait_read("phone reads m3", &phone, &rid, &m3, "pc three").await;
    let _ = pr.discard_room_key().await;
    let m4 = whisker_core::timeline::send_text(&pr, "phone four", None, &[]).await.unwrap();
    ok &= wait_read("pc reads m4", &pc, &rid, &m4, "phone four").await;
    eprintln!("killing the phone");
    drop((phone, pr));
    drop(phone_mgr);
    let phone_mgr = AccountManager::new(&phone_dir);
    phone_mgr.unlock("phone vault pass").await.unwrap();
    let phone = phone_mgr.client(phone_id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let pr = phone.get_room(&rid).unwrap();
    let _ = pr.discard_room_key().await;
    let m5 = whisker_core::timeline::send_text(&pr, "phone five after kill", None, &[]).await.unwrap();
    ok &= wait_read("pc reads m5 after the kill", &pc, &rid, &m5, "phone five").await;
    let m6 = whisker_core::timeline::send_text(&room, "pc six", None, &[]).await.unwrap();
    ok &= wait_read("phone reads m6 after the kill", &phone, &rid, &m6, "pc six").await;
    drop((phone, pr, pc, room));
    pc_mgr.lock_all().await;
    phone_mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&base);
    assert!(ok);
}
