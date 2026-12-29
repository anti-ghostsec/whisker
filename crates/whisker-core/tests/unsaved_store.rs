//! A store that can't be saved on lock isn't wiped. Apart from the other
//! tests: it damages a running store, so it runs them from a folder of its
//! own, where no other test's (or a real Whisker's) are.
#![cfg(target_os = "linux")]

use matrix_sdk::test_utils::mocks::MatrixMockServer;
use std::path::{Path, PathBuf};
use std::time::Duration;
use whisker_core::vault::Vault;
use whisker_core::{AccountId, AccountKind, AccountManager, ClientEvent, LoginRequest};

const PASS: &str = "pass phrase";

/// A server that answers a sync at once when asked not to wait, and takes
/// its time (as with nothing new to say) otherwise.
async fn quiet_server() -> MatrixMockServer {
    use wiremock::matchers::{path, query_param};
    let server = MatrixMockServer::new().await;
    server.mock_versions().ok().mount().await;
    wiremock::Mock::given(path("/_matrix/client/v3/login"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "user_id": "@example:localhost", "access_token": "tok", "device_id": "DEV"
        })))
        .mount(server.server())
        .await;
    server.mock_upload_keys().ok().mount().await;
    server.mock_query_keys().ok().mount().await;
    let answer = || wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({ "next_batch": "s1" }));
    let sync = "/_matrix/client/v3/sync";
    wiremock::Mock::given(path(sync)).and(query_param("timeout", "0")).respond_with(answer()).with_priority(1).mount(server.server()).await;
    wiremock::Mock::given(path(sync)).respond_with(answer().set_delay(Duration::from_secs(30))).with_priority(2).mount(server.server()).await;
    server
}

async fn signed_in(server: &MatrixMockServer, dir: &Path) -> (AccountManager, AccountId) {
    let mgr = AccountManager::new(dir);
    let vault = mgr.create_vault(PASS).await.unwrap();
    let mut rx = mgr.subscribe();
    let id = mgr
        .login(LoginRequest {
            vault: &vault,
            register: false,
            token: None,
            homeserver: &server.uri(),
            username: "example",
            password: "wordpass",
            kind: AccountKind::Human,
            tags: Default::default(),
            proxy: None,
            ask: None,
        })
        .await
        .unwrap();
    synced(&mut rx, id).await;
    (mgr, id)
}

async fn synced(rx: &mut tokio::sync::broadcast::Receiver<ClientEvent>, id: AccountId) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !matches!(rx.recv().await, Ok(ClientEvent::Synced { account }) if account == id) {}
    })
    .await
    .expect("no sync within 15 s");
}

fn test_dir() -> PathBuf {
    std::env::temp_dir().join(format!("whisker-loading-{}", whisker_core::vault::random_secret()))
}

/// The vault file (not a decoy) in `dir`.
fn vault_file(dir: &Path) -> PathBuf {
    let files = std::fs::read_dir(dir.join("vaults")).unwrap().flatten().map(|e| e.path());
    files.into_iter().find(|p| Vault::open::<serde_json::Value>(p, PASS).is_ok()).unwrap()
}

#[test]
fn a_store_that_cannot_be_saved_is_kept_on_lock() {
    let own = test_dir();
    std::fs::create_dir_all(&own).unwrap();
    // SAFETY: the only test in this program, and nothing else runs yet.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &own) };
    tokio::runtime::Runtime::new().unwrap().block_on(kept_on_lock(own));
}

async fn kept_on_lock(own: PathBuf) {
    let server = quiet_server().await;
    let dir = test_dir();
    let (mgr, id) = signed_in(&server, &dir).await;
    let device = mgr.client(id).await.unwrap().encryption().ed25519_key().await.unwrap();
    let root = whisker_core::stores::runtime_root(&dir);
    assert!(root.starts_with(&own), "not the test's own folder: {root:?}");
    let before = Vault::open_with::<serde_json::Value>(&vault_file(&dir), PASS).unwrap().2;
    let store = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.path().join("store"))
        .find(|s| whisker_core::stores::has_store(s))
        .unwrap();
    let keys = store.join(whisker_core::stores::KEYS_DB);
    let aside = store.join("aside");
    std::fs::rename(&keys, &aside).unwrap();
    std::fs::write(&keys, b"this is no database, so it can't be copied").unwrap();

    mgr.lock_all().await;
    assert!(aside.exists(), "the running store was wiped though it wasn't saved");
    let after = Vault::open_with::<serde_json::Value>(&vault_file(&dir), PASS).unwrap().2;
    assert!(before[&format!("store/{id}")] == after[&format!("store/{id}")], "a copy without the keys was saved");

    // Unlocking carries on from what was kept.
    std::fs::rename(&aside, &keys).unwrap();
    mgr.unlock(PASS).await.unwrap();
    assert_eq!(mgr.client(id).await.unwrap().encryption().ed25519_key().await.unwrap(), device);
    mgr.lock_all().await;
    assert!(!store.exists());
    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(own).ok();
}
