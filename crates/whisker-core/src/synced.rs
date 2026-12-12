//! Small things kept the same on all of an account's devices (an account's
//! writing style, say), through its account data on the server, sealed the
//! way bookmarks are (see [`crate::bookmarks`]): XChaCha20-Poly1305 under a
//! key made from the account's post-quantum identity, which only its own
//! devices hold, padded so the server learns nothing from the size.
//!
//! Each copy carries when it last changed; the newer one wins.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

/// Biggest value kept (servers cap an account data event at 64 KiB).
const MAX_LEN: usize = 32 * 1024;

/// What's on the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Sealed {
    v: u32,
    /// Short name of the identity it's sealed under.
    by: String,
    nonce: String,
    ct: String,
}

fn aad(kind: &str, user: &str, by: &str) -> Vec<u8> {
    [kind.as_bytes(), user.as_bytes(), by.as_bytes()].join(&0x1f)
}

/// Seals `(changed, value)` as account data of type `kind`.
fn seal(key: &[u8; 32], kind: &str, by: &str, user: &str, changed: u64, value: &serde_json::Value) -> Result<Sealed> {
    let json = serde_json::to_vec(&(changed, value))?;
    // Length, the value, then zeros up to a power of two (1 KiB at least).
    let mut plain = zeroize::Zeroizing::new(Vec::with_capacity(json.len() + 4));
    plain.extend_from_slice(&(json.len() as u32).to_le_bytes());
    plain.extend_from_slice(&json);
    let padded = plain.len().next_power_of_two().max(1024);
    if padded > MAX_LEN {
        bail!("too big to keep on the server");
    }
    plain.resize(padded, 0);
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).expect("the system's random numbers");
    let ct = XChaCha20Poly1305::new(&Key::from(*key))
        .encrypt(&XNonce::from(nonce), Payload { msg: &plain, aad: &aad(kind, user, by) })
        .map_err(|_| anyhow::anyhow!("couldn't seal it"))?;
    Ok(Sealed { v: 1, by: by.to_owned(), nonce: B64.encode(nonce), ct: B64.encode(ct) })
}

fn open(key: &[u8; 32], kind: &str, user: &str, sealed: &Sealed) -> Result<(u64, serde_json::Value)> {
    if sealed.v != 1 {
        bail!("saved by a newer Whisker");
    }
    let ct = B64.decode(&sealed.ct).context("broken copy on the server")?;
    let nonce: [u8; 24] = B64.decode(&sealed.nonce).ok().and_then(|n| n.try_into().ok()).context("broken copy on the server")?;
    let plain = zeroize::Zeroizing::new(
        XChaCha20Poly1305::new(&Key::from(*key))
            .decrypt(&XNonce::from(nonce), Payload { msg: &ct, aad: &aad(kind, user, &sealed.by) })
            .map_err(|_| anyhow::anyhow!("the copy on the server doesn't open"))?,
    );
    let len = u32::from_le_bytes(plain.get(..4).context("broken copy on the server")?.try_into()?) as usize;
    Ok(serde_json::from_slice(plain.get(4..4 + len).context("broken copy on the server")?)?)
}

/// Brings this device's `(changed, value)` and the server's sealed copy of
/// account data `kind` together. Returns the server's when it's newer
/// (`None` when this device's stands, or the device doesn't hold the
/// account's identity), and puts this device's there when it's newer.
/// `purpose` names what the identity's key is made for.
pub async fn sync(client: &matrix_sdk::Client, kind: &str, purpose: &str, changed: u64, value: &serde_json::Value) -> Result<Option<(u64, serde_json::Value)>> {
    use matrix_sdk::ruma::events::{AnyGlobalAccountDataEventContent, GlobalAccountDataEventType};
    use matrix_sdk::ruma::serde::Raw;
    let Some((key, by)) = crate::secure::account_key(client, purpose) else { return Ok(None) };
    let user = client.user_id().context("not logged in")?.to_string();
    let account = client.account();
    let event = GlobalAccountDataEventType::from(kind.to_owned());
    let remote = match account.fetch_account_data(event.clone()).await? {
        None => None,
        Some(raw) => {
            let sealed: Sealed = raw.deserialize_as_unchecked().context("broken copy on the server")?;
            if sealed.by != by {
                // Sealed under another identity: this device's is out of
                // date (or the account's was made again). Left alone.
                bail!("the copy on the server is sealed under another identity");
            }
            Some(open(&*key, kind, &user, &sealed)?)
        }
    };
    match remote {
        Some((at, v)) if at > changed => Ok(Some((at, v))),
        Some((at, _)) if at == changed => Ok(None),
        _ if changed == 0 => Ok(None),
        _ => {
            let sealed = seal(&*key, kind, &by, &user, changed, value)?;
            let raw: Raw<AnyGlobalAccountDataEventContent> = Raw::new(&serde_json::to_value(&sealed)?)?.cast_unchecked();
            account.set_account_data_raw(event, raw).await?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_what_it_sealed_and_nothing_else() {
        let key = [7u8; 32];
        let v = serde_json::json!({ "mode": 2, "words": "so > anyways" });
        let s = seal(&key, "org.whisker.x", "id1", "@a:x", 42, &v).unwrap();
        assert_eq!(open(&key, "org.whisker.x", "@a:x", &s).unwrap(), (42, v));
        assert!(open(&key, "org.whisker.x", "@b:x", &s).is_err());
        assert!(open(&key, "org.whisker.y", "@a:x", &s).is_err());
        assert!(open(&[8u8; 32], "org.whisker.x", "@a:x", &s).is_err());
        // Padded: a short value and a longer one look the same size.
        let short = seal(&key, "k", "id1", "@a:x", 1, &serde_json::json!(1)).unwrap();
        let long = seal(&key, "k", "id1", "@a:x", 1, &serde_json::json!("x".repeat(300))).unwrap();
        assert_eq!(short.ct.len(), long.ct.len());
    }
}
