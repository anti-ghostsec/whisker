//! The recovery key, end to end against a real server: a key made on one
//! login verifies a fresh one. Run by hand against a throwaway server:
//!
//! WHISKER_LIVE_HS=http://127.0.0.1:6167 WHISKER_LIVE_USER=name WHISKER_LIVE_PASS=… \
//!   cargo test -p whisker-core --test recovery_live -- --ignored --nocapture

use matrix_sdk::Client;
use matrix_sdk::config::SyncSettings;

async fn login(hs: &str, user: &str, pass: &str) -> Client {
    let c = Client::builder().homeserver_url(hs).build().await.unwrap();
    c.matrix_auth().login_username(user, pass).initial_device_display_name("live test").await.unwrap();
    c.sync_once(SyncSettings::default()).await.unwrap();
    c
}

#[tokio::test]
#[ignore]
async fn recovery_key_verifies_a_new_login() {
    let (Ok(hs), Ok(user), Ok(pass)) = (std::env::var("WHISKER_LIVE_HS"), std::env::var("WHISKER_LIVE_USER"), std::env::var("WHISKER_LIVE_PASS")) else {
        eprintln!("WHISKER_LIVE_* not set: skipped");
        return;
    };
    let a = login(&hs, &user, &pass).await;
    assert!(whisker_core::verify::ensure_identity(&a, Some(&pass)).await.unwrap());
    let key = whisker_core::verify::enable_recovery(&a).await.unwrap().expect("a new key");
    eprintln!("first login: verified {} at once", whisker_core::verify::own_session(&a).await);
    a.sync_once(SyncSettings::default()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    eprintln!("first login: verified {} after a sync", whisker_core::verify::own_session(&a).await);

    // As written down: with its spaces, maybe a line break, maybe spaces lost.
    for (what, typed) in [("as shown", key.clone()), ("no spaces", key.replace(' ', "")), ("line break", key.replacen(' ', "\n", 3))] {
        let b = login(&hs, &user, &pass).await;
        let before = whisker_core::verify::own_session(&b).await;
        let r = b.encryption().recovery().recover(typed.trim()).await;
        // Its own identity is learnt in the background: a moment to settle.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let after = whisker_core::verify::own_session(&b).await;
        eprintln!("{what}: recover → {r:?}; verified before {before}, after {after}");
        b.matrix_auth().logout().await.ok();
    }

    // A new key made on a verified session: the old one stops working, the
    // new one verifies a fresh login.
    let new_key = whisker_core::verify::new_recovery_key(&a).await.unwrap();
    assert_ne!(new_key, key);
    let b = login(&hs, &user, &pass).await;
    let old = b.encryption().recovery().recover(&key).await;
    eprintln!("old key after a new one: {old:?}");
    assert!(old.is_err(), "the old key still works");
    b.encryption().recovery().recover(&new_key).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let after = whisker_core::verify::own_session(&b).await;
    eprintln!("new key: verified after {after}");
    assert_eq!(after, 2);
    b.matrix_auth().logout().await.ok();
    a.matrix_auth().logout().await.ok();
}
