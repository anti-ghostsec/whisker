//! Secure rooms end to end against a real server: two new accounts, a room
//! with the post-quantum lock and a hidden name. The first message is sent
//! before the other has joined (so before its key is known); it must still
//! reach them, as must the hidden name. Run by hand against a throwaway
//! server that hands out accounts with a registration token:
//!
//! WHISKER_LIVE_HS=http://127.0.0.1:6167 WHISKER_LIVE_TOKEN=… \
//!   cargo test -p whisker-core --test secure_live -- --ignored --nocapture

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
    whisker_core::secure::set_lock_off(room.room_id(), true);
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
    let old = whisker_core::rooms::create_room(&a, whisker_core::rooms::NewRoom { name: "Plain room".into(), topic: "t".into(), public: false, alias: String::new(), encrypted: true, invite: vec![dave.clone()], secure: Default::default(), direct: false }).await.unwrap();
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
    let new = whisker_core::rooms::move_to_pq(&a, &old).await.unwrap();
    assert!(whisker_core::secure::kind(&new).await.pq);
    until("dave's invitation to the new room", || async { b.get_room(new.room_id()).is_some_and(|r| r.state() == matrix_sdk::RoomState::Invited) }).await;
    eprintln!("moved to {} and dave was invited", new.room_id());
    mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}
