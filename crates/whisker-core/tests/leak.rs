//! Nothing goes around the proxy. An account is given a proxy (a fake SOCKS5
//! one here, which writes down where each connection asked to go and with
//! which login, then refuses it). Its "homeserver" is a listener that must
//! never be reached directly, and the environment's proxy settings point at
//! another that must never be reached at all. Then the account signs in, a
//! link preview is fetched for it, and Whisker looks for updates: every
//! connection has to show up at the SOCKS proxy, on circuits of their own
//! (different logins). A planted direct request checks that the traps
//! catch one.

#![recursion_limit = "256"]

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use whisker_core::{AccountKind, AccountManager, LoginRequest};

/// A listener that only counts who connects.
async fn trap() -> (String, Arc<Mutex<u32>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let hits = Arc::new(Mutex::new(0));
    let h = hits.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            *h.lock().unwrap() += 1;
            drop(s);
        }
    });
    (addr, hits)
}

/// (where to, SOCKS username) for every connection asked of the proxy.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

async fn fake_socks() -> (String, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let seen: Seen = Arc::default();
    let s2 = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let seen = s2.clone();
            tokio::spawn(async move {
                let mut head = [0u8; 2];
                s.read_exact(&mut head).await?;
                let mut methods = vec![0u8; head[1] as usize];
                s.read_exact(&mut methods).await?;
                let mut user = String::new();
                if methods.contains(&2) {
                    s.write_all(&[5, 2]).await?;
                    let mut v = [0u8; 2];
                    s.read_exact(&mut v).await?;
                    let mut u = vec![0u8; v[1] as usize];
                    s.read_exact(&mut u).await?;
                    let mut pl = [0u8; 1];
                    s.read_exact(&mut pl).await?;
                    let mut p = vec![0u8; pl[0] as usize];
                    s.read_exact(&mut p).await?;
                    user = String::from_utf8_lossy(&u).into_owned();
                    s.write_all(&[1, 0]).await?;
                } else {
                    s.write_all(&[5, 0]).await?;
                }
                let mut req = [0u8; 4];
                s.read_exact(&mut req).await?;
                let host = match req[3] {
                    1 => {
                        let mut a = [0u8; 4];
                        s.read_exact(&mut a).await?;
                        std::net::Ipv4Addr::from(a).to_string()
                    }
                    3 => {
                        let mut n = [0u8; 1];
                        s.read_exact(&mut n).await?;
                        let mut h = vec![0u8; n[0] as usize];
                        s.read_exact(&mut h).await?;
                        String::from_utf8_lossy(&h).into_owned()
                    }
                    _ => {
                        let mut a = [0u8; 16];
                        s.read_exact(&mut a).await?;
                        std::net::Ipv6Addr::from(a).to_string()
                    }
                };
                let mut port = [0u8; 2];
                s.read_exact(&mut port).await?;
                seen.lock().unwrap().push((format!("{host}:{}", u16::from_be_bytes(port)), user));
                // "Connection refused", and closed.
                s.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                Ok::<_, std::io::Error>(())
            });
        }
    });
    (addr, seen)
}

/// The environment's proxy settings point at a trap: Whisker's clients
/// must not read them.
async fn trap_the_environment() -> Arc<Mutex<u32>> {
    let (env_trap, hits) = trap().await;
    for k in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        // SAFETY: set before any client here is made; the other test in
        // this file sets the same values.
        unsafe { std::env::set_var(k, format!("http://{env_trap}")) };
    }
    hits
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_around_the_proxy() {
    let env_hits = trap_the_environment().await;
    let (direct, direct_hits) = trap().await;
    let (socks, seen) = fake_socks().await;
    let proxy = format!("socks5h://{socks}");

    let dir = std::env::temp_dir().join(format!("whisker-leak-{}", whisker_core::vault::random_secret()));
    let mgr = AccountManager::new(&dir);
    let vault = mgr.create_vault("leak test vault").await.unwrap();
    let home = format!("http://{direct}");
    // Two accounts on the same proxy: each its own circuit.
    for name in ["leak1", "leak2"] {
        let r = tokio::time::timeout(
            Duration::from_secs(60),
            mgr.login(LoginRequest { vault: &vault, register: false, token: None, homeserver: &home, username: name, password: "a long test password", kind: AccountKind::Human, tags: Default::default(), proxy: Some(proxy.clone()), ask: None }),
        )
        .await;
        assert!(!matches!(r, Ok(Ok(_))), "signing in can't have worked");
    }
    // A link preview, through a circuit of its own.
    let fetch_proxy = whisker_core::circuit::fetch(&proxy, "an account's secret", "https://example.org/page");
    let _ = whisker_core::link_preview::fetch("https://example.org/page", Some(&fetch_proxy), None).await;
    // Looking for updates.
    let _ = whisker_core::update::check(Some(&whisker_core::circuit::app(&proxy, "updates"))).await;

    let seen = seen.lock().unwrap().clone();
    eprintln!("through the proxy: {seen:?}");
    assert_eq!(*direct_hits.lock().unwrap(), 0, "the homeserver was reached directly");
    assert_eq!(*env_hits.lock().unwrap(), 0, "the environment's proxy was used");
    let to_home: std::collections::HashSet<&str> = seen.iter().filter(|(to, _)| *to == direct).map(|(_, u)| u.as_str()).collect();
    assert_eq!(to_home.len(), 2, "each account has its own circuit: {seen:?}");
    assert!(!to_home.contains(""), "an account's connection had no circuit login");
    let preview: Vec<_> = seen.iter().filter(|(to, _)| to.starts_with("example.org:")).collect();
    assert!(!preview.is_empty() && preview.iter().all(|(_, u)| !to_home.contains(u.as_str())), "the preview went over an account's circuit");
    assert!(seen.iter().any(|(to, u)| to.contains("github") && !u.is_empty() && !to_home.contains(u.as_str())), "looking for updates didn't go through the proxy on its own circuit");
    mgr.lock_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The traps catch what they're for: a direct request is seen.
#[tokio::test(flavor = "multi_thread")]
async fn a_planted_direct_request_is_caught() {
    let _ = trap_the_environment().await;
    let (direct, hits) = trap().await;
    let http = whisker_core::tls::http_builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
    let _ = http.get(format!("http://{direct}/")).send().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*hits.lock().unwrap(), 1);
}
