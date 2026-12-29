//! Accounts loading after an unlock: a quiet one shows up at once, and one
//! whose saved data is damaged says so and loses nothing.

use matrix_sdk::test_utils::mocks::MatrixMockServer;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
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

#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_account_syncs_at_once_after_unlocking() {
    let server = quiet_server().await;
    let dir = test_dir();
    let (mgr, id) = signed_in(&server, &dir).await;
    mgr.lock_all().await;
    let mut rx = mgr.subscribe();
    let started = Instant::now();
    mgr.unlock(PASS).await.unwrap();
    synced(&mut rx, id).await;
    eprintln!("synced {:?} after unlocking began", started.elapsed());
    mgr.lock_all().await;
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_store_is_said_and_never_replaced() {
    let server = quiet_server().await;
    let dir = test_dir();
    let (mgr, id) = signed_in(&server, &dir).await;
    mgr.lock_all().await;

    let path = vault_file(&dir);
    let key = format!("store/{id}");
    let (v, profile, mut att) = Vault::open_with::<serde_json::Value>(&path, PASS).unwrap();
    let good = att[&key].clone();
    let damaged = good[..good.len() / 2].to_vec();
    att.insert(key.clone(), damaged.clone());
    v.save_with(&profile, &att).unwrap();
    drop(v);

    let mut rx = mgr.subscribe();
    mgr.unlock(PASS).await.unwrap();
    assert!(mgr.accounts().await.is_empty(), "it ran on an empty store");
    let said = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ClientEvent::AccountError { account, message }) = rx.recv().await {
                return (account, message);
            }
        }
    })
    .await
    .expect("nothing said about it");
    assert_eq!(said.0, id);
    assert!(said.1.contains("saved data"), "{}", said.1);
    let missing = mgr.not_loaded().await;
    assert_eq!(missing.iter().map(|m| (m.1, m.2.as_str())).collect::<Vec<_>>(), vec![(id, "@example:localhost")]);
    assert!(mgr.load_again(id).await.is_err());
    mgr.lock_all().await;
    let (v, profile, mut att) = Vault::open_with::<serde_json::Value>(&path, PASS).unwrap();
    assert!(att[&key] == damaged, "the copy in the vault was replaced");

    // With a good copy it loads again.
    att.insert(key, good);
    v.save_with(&profile, &att).unwrap();
    drop(v);
    mgr.unlock(PASS).await.unwrap();
    assert_eq!(mgr.accounts().await.len(), 1);
    assert!(mgr.not_loaded().await.is_empty());
    mgr.load_again(id).await.unwrap();
    mgr.lock_all().await;
    std::fs::remove_dir_all(dir).ok();
}
