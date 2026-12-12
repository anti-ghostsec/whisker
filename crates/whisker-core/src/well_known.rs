//! A server's `/.well-known/matrix/client`: where its client API is.
//! One reader for signing in, browsing another server's rooms and fetching
//! files from it, so all three follow the same rules.

use std::time::Duration;

/// Where a server that's reached through a relay (for apps that can't use
/// its port) can also be reached directly, faster, for apps that look:
/// `"org.anoncat.direct": {"base_url": "https://hs.example.org:65123"}` in
/// its `.well-known/matrix/client`. Other apps ignore it and use the relay
/// in `m.homeserver`.
pub const DIRECT: &str = "org.anoncat.direct";

/// The client API addresses `origin` (`https://server`) names, asked with
/// `http`: the direct one ([`DIRECT`]) first if it names one, then
/// `m.homeserver`; `None` if it names none within ten seconds. Never from
/// https down to plain http.
pub async fn addresses(http: &reqwest::Client, origin: &str) -> Option<Vec<String>> {
    let url = format!("{origin}/.well-known/matrix/client");
    let v: serde_json::Value = tokio::time::timeout(Duration::from_secs(10), async {
        http.get(url).send().await.ok()?.error_for_status().ok()?.json().await.ok()
    })
    .await
    .ok()??;
    let base = |key: &str| v.get(key)?.get("base_url")?.as_str().map(|b| b.trim().trim_end_matches('/').to_owned());
    let ok = |b: &String| {
        let ok = b.starts_with("https://") || (b.starts_with("http://") && origin.starts_with("http://"));
        if !ok {
            tracing::warn!("ignoring the homeserver address {} names: it isn't https", crate::short(origin));
        }
        ok
    };
    let home = base("m.homeserver").filter(ok)?;
    Some(base(DIRECT).filter(ok).filter(|d| *d != home).into_iter().chain([home]).collect())
}

/// The address `origin` names for every app (`m.homeserver`).
pub async fn homeserver(http: &reqwest::Client, origin: &str) -> Option<String> {
    addresses(http, origin).await?.pop()
}
