//! Bookmarks: messages saved to come back to later.
//!
//! Each one keeps a small copy of what it points at (who, where, when, the
//! first few hundred characters), so the list reads without loading any
//! room, and a bookmark still says what it was after the message is gone.
//!
//! Kept in two places:
//! - in the vault (encrypted on this device), so they're there offline and
//!   at once;
//! - in your account data on the server, so your other devices have them
//!   too, but sealed: XChaCha20-Poly1305 under a key made from the
//!   account's post-quantum identity, which only your own devices (given
//!   it through the recovery key or emoji verification) hold. The server
//!   sees one blob, compressed and padded to a power of two, so not even
//!   how many bookmarks there are, let alone which rooms or messages.
//!   (Account data other apps keep bookmarks in is plain: the server, and
//!   anyone who runs it, reads every room and message you saved.)
//!
//! Devices change the list independently: every bookmark carries when it
//! last changed, and the newer change wins. Taking one away leaves a mark
//! (kept 90 days) so a device that hadn't heard doesn't bring it back.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};

/// Where they're kept in the vault: each account's list, by user id.
pub const VAULT_KEY: &str = "bookmarks";

/// Its account data type on the server; parts past the first are this
/// with `.1`, `.2`, … after it.
pub const EVENT_TYPE: &str = "org.whisker.bookmarks";
/// What the identity's key is made for.
const PURPOSE: &str = "bookmarks v1";
/// Most of a message kept with its bookmark.
pub const TEXT_KEPT: usize = 600;
/// How long a taken-away bookmark's mark is kept.
const FORGET_AFTER_MS: u64 = 90 * 24 * 3600 * 1000;
/// Base64 characters in one account data event (servers cap an event at
/// 64 KiB).
const PART_LEN: usize = 32 * 1024;
/// At most this many parts (4 MiB of bookmarks, compressed).
const MAX_PARTS: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    pub room: String,
    pub event: String,
    /// The room's name when it was saved.
    #[serde(default)]
    pub room_name: String,
    pub sender: String,
    #[serde(default)]
    pub sender_name: String,
    /// The start of its text (or a file's name).
    #[serde(default)]
    pub text: String,
    /// What it carries: 0 text, then as a message row's `media`.
    #[serde(default)]
    pub media: u8,
    /// When the message was sent (ms).
    #[serde(default)]
    pub sent: u64,
    /// When it was bookmarked (ms).
    pub saved: u64,
    /// When this bookmark last changed (ms): the newer change wins.
    pub changed: u64,
    /// Taken away (kept as a mark for a while; see the top).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

impl Bookmark {
    fn key(&self) -> (&str, &str) {
        (&self.room, &self.event)
    }
}

/// The start of a message's text, as kept with its bookmark.
pub fn excerpt(text: &str) -> String {
    let t = text.trim();
    match t.char_indices().nth(TEXT_KEPT) {
        Some((i, _)) => format!("{}…", t[..i].trim_end()),
        None => t.to_owned(),
    }
}

/// The bookmarks to show, newest saved first.
pub fn shown(list: &[Bookmark]) -> Vec<&Bookmark> {
    let mut v: Vec<&Bookmark> = list.iter().filter(|b| !b.removed).collect();
    v.sort_by(|a, b| b.saved.cmp(&a.saved).then_with(|| a.event.cmp(&b.event)));
    v
}

/// Whether this message is bookmarked.
pub fn has(list: &[Bookmark], room: &str, event: &str) -> bool {
    list.iter().any(|b| !b.removed && b.room == room && b.event == event)
}

/// Bookmarks `b` (or brings it back), at `now` (ms).
pub fn add(list: &mut Vec<Bookmark>, mut b: Bookmark, now: u64) {
    let now = now.max(clock(list) + 1);
    b.saved = now;
    b.changed = now;
    b.removed = false;
    b.text = excerpt(&b.text);
    list.retain(|x| x.key() != b.key());
    list.push(b);
}

/// Takes the bookmark on `event` away, at `now` (ms). Whether there was one.
pub fn remove(list: &mut [Bookmark], room: &str, event: &str, now: u64) -> bool {
    let now = now.max(clock(list) + 1);
    let Some(b) = list.iter_mut().find(|b| !b.removed && b.room == room && b.event == event) else { return false };
    b.removed = true;
    b.changed = now;
    b.text.clear();
    b.sender_name.clear();
    b.room_name.clear();
    true
}

/// The latest change in the list: a new one is always later, even when
/// this device's clock is behind another's.
fn clock(list: &[Bookmark]) -> u64 {
    list.iter().map(|b| b.changed).max().unwrap_or(0)
}

/// Both lists together: per message, the newer change. Marks of taken-away
/// bookmarks older than 90 days (before `now`) are dropped.
pub fn merge(a: &[Bookmark], b: &[Bookmark], now: u64) -> Vec<Bookmark> {
    let mut by: BTreeMap<(String, String), Bookmark> = BTreeMap::new();
    for x in a.iter().chain(b) {
        let k = (x.room.clone(), x.event.clone());
        match by.get(&k) {
            Some(have) if (have.changed, have.removed) >= (x.changed, x.removed) => {}
            _ => {
                by.insert(k, x.clone());
            }
        }
    }
    by.into_values().filter(|x| !x.removed || now.saturating_sub(x.changed) < FORGET_AFTER_MS).collect()
}

/// Whether two lists hold the same (in any order).
pub fn same(a: &[Bookmark], b: &[Bookmark]) -> bool {
    let sorted = |l: &[Bookmark]| {
        let mut v = l.to_vec();
        v.sort_by(|x, y| x.key().cmp(&y.key()));
        v
    };
    a.len() == b.len() && sorted(a) == sorted(b)
}

/// The sealed list, as kept on the server: the first part (with how many
/// there are) and the rest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sealed {
    pub v: u32,
    /// Short name of the identity it's sealed under.
    pub by: String,
    pub nonce: String,
    pub parts: usize,
    /// This part of the ciphertext (base64).
    pub ct: String,
}

fn aad(user: &str, by: &str) -> Vec<u8> {
    [EVENT_TYPE.as_bytes(), user.as_bytes(), by.as_bytes()].join(&0x1f)
}

/// Seals the list for the server: the first part, then the others.
pub fn seal(key: &[u8; 32], by: &str, user: &str, list: &[Bookmark]) -> Result<(Sealed, Vec<String>)> {
    let json = serde_json::to_vec(list)?;
    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(&json)?;
    let packed = z.finish()?;
    // Length, the list, then zeros up to a power of two (4 KiB at least).
    let mut plain = zeroize::Zeroizing::new(Vec::with_capacity(packed.len() + 4));
    plain.extend_from_slice(&(packed.len() as u32).to_le_bytes());
    plain.extend_from_slice(&packed);
    let padded = plain.len().next_power_of_two().max(4096);
    plain.resize(padded, 0);
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).expect("the system's random numbers");
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    let ct = cipher
        .encrypt(&XNonce::from(nonce), Payload { msg: &plain, aad: &aad(user, by) })
        .map_err(|_| anyhow::anyhow!("couldn't seal the bookmarks"))?;
    let all = B64.encode(ct);
    let mut parts: Vec<String> = all.as_bytes().chunks(PART_LEN).map(|c| String::from_utf8(c.to_vec()).expect("base64 is ASCII")).collect();
    if parts.len() > MAX_PARTS {
        bail!("too many bookmarks to keep on the server");
    }
    let first = parts.remove(0);
    Ok((Sealed { v: 1, by: by.to_owned(), nonce: B64.encode(nonce), parts: parts.len() + 1, ct: first }, parts))
}

/// Opens a sealed list (`rest`: its parts past the first, in order).
pub fn open(key: &[u8; 32], user: &str, sealed: &Sealed, rest: &[String]) -> Result<Vec<Bookmark>> {
    if sealed.v != 1 {
        bail!("bookmarks saved by a newer Whisker");
    }
    if rest.len() + 1 != sealed.parts {
        bail!("some of the bookmarks' parts are missing");
    }
    let mut all = sealed.ct.clone();
    for p in rest {
        all.push_str(p);
    }
    let ct = B64.decode(all).context("broken bookmarks")?;
    let nonce: [u8; 24] = B64.decode(&sealed.nonce).ok().and_then(|n| n.try_into().ok()).context("broken bookmarks")?;
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    let plain = zeroize::Zeroizing::new(
        cipher
            .decrypt(&XNonce::from(nonce), Payload { msg: &ct, aad: &aad(user, &sealed.by) })
            .map_err(|_| anyhow::anyhow!("the bookmarks on the server don't open (changed while read, or sealed under another identity)"))?,
    );
    let len = u32::from_le_bytes(plain.get(..4).context("broken bookmarks")?.try_into()?) as usize;
    let packed = plain.get(4..4 + len).context("broken bookmarks")?;
    let mut json = Vec::new();
    flate2::read::DeflateDecoder::new(packed).take(64 << 20).read_to_end(&mut json)?;
    Ok(serde_json::from_slice(&json)?)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// What [`sync`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Synced {
    /// The list, with what the server had folded in (and the server given
    /// what it was missing).
    Both(Vec<Bookmark>),
    /// This device doesn't have the account's identity: the list stays here.
    LocalOnly,
}

/// Folds the sealed copy on the server into `local`, and puts the result
/// back when the server's was behind.
pub async fn sync(client: &matrix_sdk::Client, local: &[Bookmark]) -> Result<Synced> {
    use matrix_sdk::ruma::events::{AnyGlobalAccountDataEventContent, GlobalAccountDataEventType};
    use matrix_sdk::ruma::serde::Raw;
    let Some((key, by)) = crate::secure::account_key(client, PURPOSE) else { return Ok(Synced::LocalOnly) };
    let user = client.user_id().context("not logged in")?.to_string();
    let account = client.account();
    let kind = |i: usize| GlobalAccountDataEventType::from(if i == 0 { EVENT_TYPE.to_owned() } else { format!("{EVENT_TYPE}.{i}") });
    let remote: Option<Vec<Bookmark>> = match account.fetch_account_data(kind(0)).await? {
        None => None,
        Some(raw) => {
            let sealed: Sealed = raw.deserialize_as_unchecked().context("broken bookmarks on the server")?;
            if sealed.by != by {
                // Sealed under another identity: this device's is out of
                // date (or the account's was made again). Left alone.
                bail!("the bookmarks on the server are sealed under another identity");
            }
            let mut rest = Vec::new();
            for i in 1..sealed.parts.min(MAX_PARTS) {
                let part = account.fetch_account_data(kind(i)).await?.context("a part of the bookmarks is missing")?;
                let v: serde_json::Value = part.deserialize_as_unchecked()?;
                rest.push(v["ct"].as_str().context("broken bookmarks")?.to_owned());
            }
            Some(open(&key, &user, &sealed, &rest)?)
        }
    };
    let merged = merge(local, remote.as_deref().unwrap_or_default(), now_ms());
    if remote.as_deref().is_none_or(|r| !same(r, &merged)) {
        let (first, rest) = seal(&key, &by, &user, &merged)?;
        let raw = |v: serde_json::Value| -> Result<Raw<AnyGlobalAccountDataEventContent>> { Ok(Raw::new(&v)?.cast_unchecked()) };
        // The other parts first: one read between the two writes fails to
        // open (and is tried again later), never reads half of each.
        for (i, ct) in rest.iter().enumerate() {
            account.set_account_data_raw(kind(i + 1), raw(serde_json::json!({ "ct": ct }))?).await?;
        }
        account.set_account_data_raw(kind(0), raw(serde_json::to_value(&first)?)?).await?;
    }
    Ok(Synced::Both(merged))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(event: &str, changed: u64) -> Bookmark {
        Bookmark {
            room: "!r:x".into(),
            event: event.into(),
            room_name: "Room".into(),
            sender: "@a:x".into(),
            sender_name: "A".into(),
            text: "hello".into(),
            media: 0,
            sent: 1,
            saved: changed,
            changed,
            removed: false,
        }
    }

    #[test]
    fn newer_change_wins_and_removals_stick() {
        let mut here = vec![b("$1", 10), b("$2", 10)];
        let there = vec![b("$1", 10), b("$2", 10), b("$3", 20)];
        assert!(remove(&mut here, "!r:x", "$1", 30));
        let m = merge(&here, &there, 40);
        assert_eq!(shown(&m).iter().map(|x| x.event.as_str()).collect::<Vec<_>>(), ["$3", "$2"]);
        // The other device's older copy doesn't bring it back.
        assert!(!has(&merge(&there, &m, 40), "!r:x", "$1"));
        // Bookmarked again later: back.
        let mut again = m.clone();
        add(&mut again, b("$1", 0), 35);
        assert!(has(&merge(&m, &again, 40), "!r:x", "$1"));
        // A mark is forgotten after 90 days.
        assert!(merge(&m, &[], 30 + FORGET_AFTER_MS).iter().all(|x| x.event != "$1"));
    }

    #[test]
    fn a_change_is_later_than_any_seen() {
        let mut l = vec![b("$1", 1_000_000)];
        add(&mut l, b("$2", 0), 5);
        assert!(l.iter().find(|x| x.event == "$2").unwrap().changed > 1_000_000);
    }

    #[test]
    fn sealed_list_opens_only_with_its_key_and_hides_its_size() {
        let key = [7u8; 32];
        let list: Vec<Bookmark> = (0..3).map(|i| b(&format!("$e{i}"), i)).collect();
        let (first, rest) = seal(&key, "id", "@a:x", &list).unwrap();
        assert!(rest.is_empty());
        assert_eq!(open(&key, "@a:x", &first, &rest).unwrap(), list);
        assert!(open(&[8u8; 32], "@a:x", &first, &rest).is_err(), "another key");
        assert!(open(&key, "@b:x", &first, &rest).is_err(), "another account");
        // One bookmark or three: the same size.
        let (one, _) = seal(&key, "id", "@a:x", &list[..1]).unwrap();
        assert_eq!(one.ct.len(), first.ct.len());
        assert!(!first.ct.contains("hello"));
    }

    #[test]
    fn a_big_list_goes_in_parts() {
        let key = [1u8; 32];
        // Text that doesn't compress, so it takes several parts.
        let list: Vec<Bookmark> = (0..300)
            .map(|i| {
                let mut x = b(&format!("$e{i}"), i);
                let mut r = [0u8; 300];
                getrandom::fill(&mut r).unwrap();
                x.text = B64.encode(r);
                x
            })
            .collect();
        let (first, rest) = seal(&key, "id", "@a:x", &list).unwrap();
        assert!(!rest.is_empty() && first.parts == rest.len() + 1);
        assert!(rest.iter().all(|p| p.len() <= PART_LEN));
        assert_eq!(open(&key, "@a:x", &first, &rest).unwrap(), list);
        assert!(open(&key, "@a:x", &first, &rest[1..]).is_err(), "a part missing");
    }

    #[test]
    fn excerpt_is_cut_on_a_character() {
        let long = "é".repeat(TEXT_KEPT + 5);
        let e = excerpt(&long);
        assert!(e.ends_with('…') && e.chars().count() == TEXT_KEPT + 1);
        assert_eq!(excerpt("  hi  "), "hi");
    }
}
