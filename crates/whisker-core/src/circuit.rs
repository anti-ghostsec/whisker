//! Separate Tor circuits. Tor puts connections that come with different
//! SOCKS usernames and passwords on different circuits (its
//! `IsolateSOCKSAuth`, on by default), so each account's proxy address gets
//! its own made-up login: a server or exit relay that sees two accounts
//! can't tell from the circuit that they're one person. One-off fetches
//! (link previews, videos) get one per account and site, and Whisker's own
//! (updates, the address list) one per purpose, made afresh each run.
//!
//! The login goes only to the proxy and means nothing to it beyond that:
//! proxies that don't ask for one still let the connection through (the
//! client offers "no login" too). A proxy address that already has a login,
//! or isn't SOCKS5, is used as it is.

use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// What Whisker's own fetches are told apart by, for this run only.
static RUN: LazyLock<String> = LazyLock::new(crate::vault::random_secret);

/// `proxy` with a login made from `seed` and `purpose`.
pub fn isolate(proxy: &str, seed: &str, purpose: &str) -> String {
    let Some((scheme, rest)) = proxy.split_once("://") else { return proxy.to_owned() };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "socks5" | "socks5h") {
        return proxy.to_owned();
    }
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.contains('@') {
        return proxy.to_owned();
    }
    let mut h = Sha256::new();
    h.update(b"whisker circuit\0");
    h.update(seed.as_bytes());
    h.update([0]);
    h.update(purpose.as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("{scheme}://{}:{}@{rest}", &hex[..24], &hex[24..48])
}

/// The circuit an account's own traffic (its server) goes over.
pub fn account(proxy: &str, account_secret: &str) -> String {
    isolate(proxy, account_secret, "matrix")
}

/// The circuit a one-off fetch of `url` for an account goes over: one per
/// site, so the sites a preview or video comes from aren't seen together,
/// nor with the account's server.
pub fn fetch(proxy: &str, account_secret: &str, url: &str) -> String {
    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
    isolate(proxy, account_secret, &format!("fetch {host}"))
}

/// The circuit one of Whisker's own fetches goes over (updates, the
/// address list): none of the accounts', and new each run.
pub fn app(proxy: &str, purpose: &str) -> String {
    isolate(proxy, &RUN, purpose)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_account_and_site_gets_its_own_login() {
        let p = "socks5h://127.0.0.1:9050";
        let a = account(p, "secret a");
        let b = account(p, "secret b");
        assert!(a.starts_with("socks5h://") && a.ends_with("@127.0.0.1:9050"));
        assert_ne!(a, b);
        assert_eq!(a, account(p, "secret a"));
        let f1 = fetch(p, "secret a", "https://example.org/x");
        let f2 = fetch(p, "secret a", "https://example.com/y");
        assert_ne!(f1, f2);
        assert_ne!(f1, a);
        assert_eq!(f1, fetch(p, "secret a", "https://example.org/other"));
        assert_ne!(app(p, "updates"), app(p, "addresses"));
        // Parsed as a proxy with the login.
        let u = reqwest::Url::parse(&a).unwrap();
        assert_eq!(u.username().len(), 24);
        assert!(reqwest::Proxy::all(&a).is_ok());
    }

    #[test]
    fn other_proxies_are_left_alone() {
        assert_eq!(account("socks5h://me:pw@h:1", "s"), "socks5h://me:pw@h:1");
        assert_eq!(account("http://h:8080", "s"), "http://h:8080");
        assert_eq!(account("socks4a://h:1", "s"), "socks4a://h:1");
    }
}
