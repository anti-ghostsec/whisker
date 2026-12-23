//! The post-quantum lock of secure rooms (see docs/SECURE_ROOMS.md): each
//! device's ML-KEM-1024 key, the room secrets ("epochs") handed out under it,
//! and messages sealed with them. This part only does the cryptography and
//! keeps the keys; [`crate::secure`] moves them through the room.
//!
//! The primitives are vetted libraries: ML-KEM-1024 (FIPS 203, its
//! strongest level, NIST category 5) from
//! RustCrypto's `ml-kem`, HKDF-SHA256, and XChaCha20-Poly1305. Every message
//! sealed here also goes through Megolm, so reading it needs both broken.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use ml_kem::kem::{Decapsulate, Encapsulate, KeyExport, TryKeyInit};
use ml_kem::ml_kem_1024::{DecapsulationKey, EncapsulationKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroizing;

/// Version of what's below, in every event.
pub const VERSION: u64 = 1;
/// Type of a sealed event.
pub const MESSAGE_TYPE: &str = "org.whisker.pq.message";
/// Type of the event handing out an epoch.
pub const KEYS_TYPE: &str = "org.whisker.pq.keys";
/// Type of the event announcing a device's key.
pub const DEVICE_TYPE: &str = "org.whisker.pq.device";
/// Type of the to-device message asking an epoch's maker for a copy of it
/// (a copy that never arrived).
pub const REQUEST_TYPE: &str = "org.whisker.pq.request";
/// Type of the to-device message asking a member's devices for their keys
/// (their profile couldn't be read: their server refuses other servers'
/// profile lookups), carrying the asker's own.
pub const KEY_REQUEST_TYPE: &str = "org.whisker.pq.key_request";
/// Type of the to-device answer to [`KEY_REQUEST_TYPE`]: the device's key.
pub const KEY_OFFER_TYPE: &str = "org.whisker.pq.key_offer";

/// Encoded public key size (ML-KEM-1024).
pub const PUBLIC_KEY_LEN: usize = 1568;
/// Encapsulation size (ML-KEM-1024).
pub const KEM_LEN: usize = 1568;
/// Encapsulation size of ML-KEM-768, which Whisker used before 0.41.68:
/// copies made then still open, none are made now.
const OLD_KEM_LEN: usize = 1088;

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the system's random numbers");
    b
}

fn hkdf(ikm: &[u8], info: &[&[u8]]) -> Zeroizing<[u8; 32]> {
    let mut joined = Vec::new();
    for (i, part) in info.iter().enumerate() {
        if i > 0 {
            joined.push(0x1f);
        }
        joined.extend_from_slice(part);
    }
    let mut out = Zeroizing::new([0u8; 32]);
    hkdf::Hkdf::<sha2::Sha256>::new(Some(b"whisker pq v1"), ikm).expand(&joined, out.as_mut()).expect("32 bytes is a valid HKDF length");
    out
}

/// `user|device`, how devices are named here.
pub fn device_name(user: &str, device: &str) -> String {
    format!("{user}|{device}")
}

/// This device's ML-KEM key: only its 64-byte seed is kept.
pub struct DeviceKey {
    seed: Zeroizing<[u8; 64]>,
}

impl DeviceKey {
    pub fn generate() -> DeviceKey {
        DeviceKey { seed: Zeroizing::new(random()) }
    }

    fn dk(&self) -> DecapsulationKey {
        DecapsulationKey::from_seed((*self.seed).into())
    }

    /// The ML-KEM-768 key the same seed made before 0.41.68, for copies
    /// sent to it then.
    fn old_dk(&self) -> ml_kem::ml_kem_768::DecapsulationKey {
        ml_kem::ml_kem_768::DecapsulationKey::from_seed((*self.seed).into())
    }

    /// The public half, to announce.
    pub fn public(&self) -> Vec<u8> {
        self.dk().encapsulation_key().to_bytes().to_vec()
    }
}

/// An epoch's secret and who it is for.
pub struct Secret(Zeroizing<[u8; 32]>);

impl Secret {
    pub fn generate() -> Secret {
        Secret(Zeroizing::new(random()))
    }

    /// 32 bytes as a secret (an identity seed, to wrap like a room secret).
    pub fn from_bytes(b: &[u8]) -> Option<Secret> {
        Some(Secret(Zeroizing::new(b.try_into().ok()?)))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// One device's copy of an epoch, as sent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Copy {
    pub user: String,
    pub device: String,
    pub kem: String,
    pub wrapped: String,
}

/// `old`: a copy made for an ML-KEM-768 key (before 0.41.68). The two never
/// share a key: the label differs.
fn wrap_info<'a>(room: &'a str, epoch: &'a str, sender: &'a str, recipient: &'a str, old: bool) -> [&'a [u8]; 5] {
    [if old { b"wrap".as_slice() } else { b"wrap-1024".as_slice() }, room.as_bytes(), epoch.as_bytes(), sender.as_bytes(), recipient.as_bytes()]
}

/// Locks `secret` to a device's public key.
pub fn wrap(room: &str, epoch: &str, sender: &str, user: &str, device: &str, public: &[u8], secret: &Secret) -> Result<Copy> {
    let ek = EncapsulationKey::new_from_slice(public).map_err(|_| anyhow!("not an ML-KEM-1024 key"))?;
    let (ct, shared) = ek.encapsulate();
    let recipient = device_name(user, device);
    let key = hkdf(shared.as_slice(), &wrap_info(room, epoch, sender, &recipient, false));
    let nonce: [u8; 24] = random();
    let sealed = XChaCha20Poly1305::new(&Key::from(*key))
        .encrypt(&XNonce::from(nonce), Payload { msg: secret.0.as_slice(), aad: recipient.as_bytes() })
        .map_err(|_| anyhow!("couldn't lock the room secret"))?;
    let mut wrapped = nonce.to_vec();
    wrapped.extend_from_slice(&sealed);
    Ok(Copy { user: user.to_owned(), device: device.to_owned(), kem: B64.encode(ct.as_slice()), wrapped: B64.encode(wrapped) })
}

/// Opens this device's copy of an epoch.
pub fn unwrap(key: &DeviceKey, room: &str, epoch: &str, sender: &str, copy: &Copy) -> Result<Secret> {
    let ct = B64.decode(&copy.kem).context("a broken copy")?;
    let old = match ct.len() {
        KEM_LEN => false,
        OLD_KEM_LEN => true,
        _ => bail!("a broken copy"),
    };
    let shared = Zeroizing::new(if old {
        <[u8; 32]>::from(key.old_dk().decapsulate_slice(&ct).map_err(|_| anyhow!("a broken copy"))?)
    } else {
        <[u8; 32]>::from(key.dk().decapsulate_slice(&ct).map_err(|_| anyhow!("a broken copy"))?)
    });
    let recipient = device_name(&copy.user, &copy.device);
    let k = hkdf(shared.as_slice(), &wrap_info(room, epoch, sender, &recipient, old));
    let wrapped = B64.decode(&copy.wrapped).context("a broken copy")?;
    if wrapped.len() < 24 {
        bail!("a broken copy");
    }
    let (nonce, sealed) = wrapped.split_at(24);
    let plain = Zeroizing::new(
        XChaCha20Poly1305::new(&Key::from(*k))
            .decrypt(&XNonce::from(<[u8; 24]>::try_from(nonce).expect("24 bytes")), Payload { msg: sealed, aad: recipient.as_bytes() })
            .map_err(|_| anyhow!("this copy of the room secret isn't for this device"))?,
    );
    let secret: [u8; 32] = plain.as_slice().try_into().map_err(|_| anyhow!("a broken copy"))?;
    Ok(Secret(Zeroizing::new(secret)))
}

/// A sealed event's content (without `m.relates_to`, added outside).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sealed {
    pub v: u64,
    pub epoch: String,
    pub nonce: String,
    pub ct: String,
}

fn message_key(secret: &Secret, room: &str) -> Zeroizing<[u8; 32]> {
    hkdf(secret.0.as_slice(), &[b"msg", room.as_bytes()])
}

fn message_aad(room: &str, sender: &str, epoch: &str) -> Vec<u8> {
    [room.as_bytes(), sender.as_bytes(), epoch.as_bytes()].join(&0x1f)
}

/// Seals an event (`{type, content}`) sent by `sender`.
pub fn seal(room: &str, sender: &str, epoch: &str, secret: &Secret, event: &serde_json::Value) -> Result<Sealed> {
    let plain = Zeroizing::new(serde_json::to_vec(event)?);
    let nonce: [u8; 24] = random();
    let ct = XChaCha20Poly1305::new(&Key::from(*message_key(secret, room)))
        .encrypt(&XNonce::from(nonce), Payload { msg: &plain, aad: &message_aad(room, sender, epoch) })
        .map_err(|_| anyhow!("couldn't seal the message"))?;
    Ok(Sealed { v: VERSION, epoch: epoch.to_owned(), nonce: B64.encode(nonce), ct: B64.encode(ct) })
}

/// Opens a sealed event sent by `sender` (as the server and Megolm say).
pub fn open(room: &str, sender: &str, secret: &Secret, sealed: &Sealed) -> Result<serde_json::Value> {
    let nonce: [u8; 24] = B64.decode(&sealed.nonce).ok().and_then(|n| n.try_into().ok()).context("a broken message")?;
    let ct = B64.decode(&sealed.ct).context("a broken message")?;
    let plain = Zeroizing::new(
        XChaCha20Poly1305::new(&Key::from(*message_key(secret, room)))
            .decrypt(&XNonce::from(nonce), Payload { msg: &ct, aad: &message_aad(room, sender, &sealed.epoch) })
            .map_err(|_| anyhow!("this message doesn't open with its room secret (or wasn't sent by who it says)"))?,
    );
    Ok(serde_json::from_slice(&plain)?)
}

/// Longest epoch id taken from someone else.
const MAX_EPOCH_ID: usize = 64;
/// Longest an epoch is sent with, in seconds, before a new one starts.
pub const EPOCH_LIFETIME: u64 = 7 * 24 * 60 * 60;
/// Most messages sealed with one epoch before a new one starts.
pub const EPOCH_MESSAGES: u32 = 100;
/// Most room secrets kept per room (a member can't grow the vault for ever).
const MAX_EPOCHS: usize = 20_000;

/// A short fingerprint of a public key, so an epoch made for a device's old
/// key isn't used once it has a new one.
pub fn fingerprint(public: &[u8]) -> String {
    use sha2::Digest;
    B64.encode(&sha2::Sha256::digest(public)[..12])
}

/// A post-quantum identity (base64) as people compare it: 24 characters
/// in groups of four.
pub fn identity_fingerprint(identity: &str) -> String {
    use sha2::Digest;
    let bytes = B64.decode(identity).unwrap_or_else(|_| identity.as_bytes().to_vec());
    let hex: String = sha2::Sha256::digest(&bytes)[..12].iter().map(|b| format!("{b:02X}")).collect();
    hex.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ")
}

/// A room secret as kept.
#[derive(Clone, Serialize, Deserialize)]
struct KeptEpoch {
    /// Base64 of the secret.
    secret: String,
    /// Who it was handed to (`user|device#fingerprint`), for one this
    /// device made.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    to: BTreeSet<String>,
    /// For one this device made: the users in the room (joined or invited)
    /// when it was made. Their devices whose keys turn up later (someone
    /// invited who hadn't joined yet, an account that wasn't open) are
    /// handed it then; anyone who came after never is.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    members: BTreeSet<String>,
    /// For one this device made: the devices those members had then
    /// (`user|device`). A device that turns up later is handed it only if
    /// it was among them (or nothing was known of its owner's devices then,
    /// like someone invited whose devices hadn't been fetched): a device
    /// made since, forged or not, never gets what was said before it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    existing: BTreeSet<String>,
    #[serde(default)]
    made: u64,
    /// For one this device made: messages sealed with it.
    #[serde(default, skip_serializing_if = "is_zero")]
    sent: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Drop for KeptEpoch {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.secret.zeroize();
    }
}

/// Another device's key, and when it was said (the newest counts).
#[derive(Clone, Serialize, Deserialize)]
struct KeptKey {
    key: String,
    ts: u64,
}

/// What a device keeps for one secure room.
#[derive(Clone, Default, Serialize, Deserialize)]
struct KeptRoom {
    /// Whether the room has the lock: once seen, for good, so it can't be
    /// quietly downgraded by a server leaving it out.
    #[serde(default)]
    pq: bool,
    /// Room secrets, by `owner|epoch`.
    #[serde(default)]
    epochs: BTreeMap<String, KeptEpoch>,
    /// The epoch this device sends with (handed out in full).
    #[serde(default)]
    sending: Option<String>,
    /// Others' devices' public keys (`user|device`).
    #[serde(default)]
    keys: BTreeMap<String, KeptKey>,
    /// Whether this device's key has been announced since the last join.
    #[serde(default)]
    announced: bool,
    /// A room made without the lock whose messages this device seals
    /// anyway (the padlock turned on there).
    #[serde(default)]
    lock: bool,
    /// Someone's sealed events or keys were seen in the room (made with
    /// the lock or not): this device says its key there.
    #[serde(default)]
    seen: bool,
}

/// Everything one device keeps: its key, the rooms' secrets, and the
/// identities it has seen. Kept as JSON inside the vault.
#[derive(Serialize, Deserialize)]
pub struct Keyring {
    seed: String,
    #[serde(default)]
    rooms: BTreeMap<String, KeptRoom>,
    /// Each user's master cross-signing key as first seen (base64): a
    /// different one later, not verified, is a reset nobody approved.
    #[serde(default)]
    pins: BTreeMap<String, String>,
    /// The ML-KEM level this device's key is announced at: 768 (before
    /// 0.41.68, left out then) or 1024.
    #[serde(default)]
    kem: u16,
    /// Each device's ML-KEM key as first seen (`user|device` → base64): a
    /// different one later isn't used. Breaking a device's elliptic-curve
    /// keys (which vouch for this key) would otherwise be enough to swap
    /// it and be handed the room's earlier secrets.
    #[serde(default)]
    device_pins: BTreeMap<String, String>,
    /// This account's post-quantum identity (the ML-DSA-65 seed, base64),
    /// shared by its devices through secret storage (which the recovery key
    /// opens, AES-256: a quantum computer doesn't break it). It signs each
    /// device's published key, so a device someone forges (with Ed25519
    /// broken) can't pass as one of this account's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
    /// Others' post-quantum identities as first seen (user → base64 key).
    #[serde(default)]
    identity_pins: BTreeMap<String, String>,
    /// Others' post-quantum identities that came after a different one was
    /// pinned (user → base64 key), waiting for this account's person to
    /// accept them. Never taken by itself: Matrix's verification is Ed25519,
    /// which is what this identity guards against (with it broken, a forged
    /// device of a verified person would bring the forger's identity).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    identity_changes: BTreeMap<String, String>,
    /// Rooms whose creation event said they have the lock, as fingerprints
    /// only this device can make ([`Keyring::made_mark`]). Kept for good,
    /// after leaving too: a server that shows such a room again without the
    /// lock isn't believed. They don't say which rooms they are; someone
    /// with the unlocked vault can only check a room id they already have.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    made_locked: BTreeSet<String>,
    /// The same for rooms made with a hidden name and topic.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    made_hidden: BTreeSet<String>,
}

impl Drop for Keyring {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.seed.zeroize();
    }
}

fn epoch_key(owner: &str, epoch: &str) -> String {
    format!("{owner}|{epoch}")
}

impl Keyring {
    pub fn new() -> Keyring {
        Keyring { seed: B64.encode(*DeviceKey::generate().seed), rooms: BTreeMap::new(), pins: BTreeMap::new(), kem: 1024, device_pins: BTreeMap::new(), identity: None, identity_pins: BTreeMap::new(), identity_changes: BTreeMap::new(), made_locked: BTreeSet::new(), made_hidden: BTreeSet::new() }
    }

    pub fn from_json(json: &str) -> Result<Keyring> {
        // The error's text could quote a secret: not passed on.
        let k: Keyring = serde_json::from_str(json).map_err(|_| anyhow!("the saved keys don't read"))?;
        k.device_key()?;
        Ok(k)
    }

    pub fn to_json(&self) -> Zeroizing<String> {
        Zeroizing::new(serde_json::to_string(self).expect("plain data"))
    }

    pub fn device_key(&self) -> Result<DeviceKey> {
        let raw = Zeroizing::new(B64.decode(&self.seed).map_err(|_| anyhow!("a broken key"))?);
        let seed: [u8; 64] = raw.as_slice().try_into().map_err(|_| anyhow!("a broken key"))?;
        Ok(DeviceKey { seed: Zeroizing::new(seed) })
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.device_key().map(|k| k.public()).unwrap_or_default()
    }

    fn room(&mut self, room: &str) -> &mut KeptRoom {
        self.rooms.entry(room.to_owned()).or_default()
    }

    /// Moves keys made before 0.41.68 to ML-KEM-1024: the same seed gives
    /// the new key, which is announced again in every room. Whether
    /// anything changed (to be saved).
    pub fn upgrade(&mut self) -> bool {
        if self.kem == 1024 {
            return false;
        }
        for r in self.rooms.values_mut() {
            r.announced = false;
        }
        self.kem = 1024;
        true
    }

    /// Notes that a room has the lock, for good. Whether that's news.
    pub fn mark_pq(&mut self, room: &str) -> bool {
        !std::mem::replace(&mut self.room(room).pq, true)
    }

    pub fn is_pq(&self, room: &str) -> bool {
        self.rooms.get(room).is_some_and(|r| r.pq)
    }

    /// The fingerprint a room made with the lock (or a hidden name) is
    /// remembered by.
    fn made_mark(&self, what: &str, room: &str) -> String {
        let mut out = [0u8; 32];
        hkdf::Hkdf::<sha2::Sha256>::new(Some(b"whisker room made v1"), self.seed.as_bytes())
            .expand_multi_info(&[what.as_bytes(), b"\0", room.as_bytes()], &mut out)
            .expect("32 bytes is a valid HKDF length");
        B64.encode(out)
    }

    /// Notes what a room's creation event said it was made with: the lock,
    /// a hidden name. Only ever adds. Whether that's news.
    pub fn note_made(&mut self, room: &str, locked: bool, hidden: bool) -> bool {
        let (l, h) = (self.made_mark("lock", room), self.made_mark("hidden", room));
        let news = locked && self.made_locked.insert(l);
        (hidden && self.made_hidden.insert(h)) || news
    }

    /// Whether the room's creation event ever said it has the lock, and
    /// whether it said its name is hidden.
    pub fn made(&self, room: &str) -> (bool, bool) {
        (self.made_locked.contains(&self.made_mark("lock", room)), self.made_hidden.contains(&self.made_mark("hidden", room)))
    }

    /// Takes back [`Keyring::mark_pq`]: the room's creation event says it
    /// was made without the lock, and never said otherwise
    /// ([`Keyring::made`]). (Whisker up to 0.41.71 also marked a room
    /// on any post-quantum event seen there, which a room made without the
    /// lock carries too.) Whether it had been marked.
    pub fn unmark_pq(&mut self, room: &str) -> bool {
        !self.made(room).0 && self.rooms.get_mut(room).is_some_and(|r| std::mem::replace(&mut r.pq, false))
    }

    /// Whether this device seals its messages in a room made without the
    /// lock.
    pub fn uses_lock(&self, room: &str) -> bool {
        self.rooms.get(room).is_some_and(|r| r.lock)
    }

    /// Turns sealing in a room made without the lock on or off. Whether
    /// that changed anything.
    pub fn set_uses_lock(&mut self, room: &str, on: bool) -> bool {
        if !on && !self.rooms.contains_key(room) {
            return false;
        }
        std::mem::replace(&mut self.room(room).lock, on) != on
    }

    /// Notes that the lock is used in a room (someone's sealed event or
    /// key seen there). Whether that's news.
    pub fn mark_seen(&mut self, room: &str) -> bool {
        !std::mem::replace(&mut self.room(room).seen, true)
    }

    /// Whether anything is kept for the room (the lock used there, by this
    /// device or someone whose key was seen).
    pub fn knows(&self, room: &str) -> bool {
        self.rooms.get(room).is_some_and(|r| r.pq || r.lock || r.seen || !r.keys.is_empty() || !r.epochs.is_empty())
    }

    /// Whether `master` is the master key `user` had when first seen (it
    /// is pinned then). `verified`: the user is verified now, which moves
    /// the pin to this key.
    pub fn pinned(&mut self, user: &str, master: &str, verified: bool) -> bool {
        match self.pins.get(user) {
            Some(p) if p == master => true,
            Some(_) if !verified => false,
            _ => {
                self.pins.insert(user.to_owned(), master.to_owned());
                true
            }
        }
    }

    /// Notes another device's key (checked by the caller to be really from
    /// that device). The first key seen for a device is kept for good: a
    /// different one later is refused, whatever its time (a server sets
    /// that), so it's never handed anything. Whether it's new here.
    pub fn learn_key(&mut self, room: &str, user: &str, device: &str, public_b64: &str, ts: u64) -> Result<bool> {
        let public = B64.decode(public_b64).context("not a key")?;
        if public.len() != PUBLIC_KEY_LEN || EncapsulationKey::new_from_slice(&public).is_err() {
            bail!("not an ML-KEM-1024 key (a device on Whisker before 0.41.68 has an ML-KEM-768 one: it needs updating)");
        }
        let key = B64.encode(&public);
        let name = device_name(user, device);
        // Pinned before 0.41.80: the key already kept in any room.
        let pinned = self.device_pins.get(&name).cloned().or_else(|| {
            self.rooms.values().filter_map(|r| r.keys.get(&name)).find(|k| B64.decode(&k.key).is_ok_and(|b| b.len() == PUBLIC_KEY_LEN)).map(|k| k.key.clone())
        });
        match pinned {
            Some(p) if p != key => bail!("{name} has a different post-quantum key from the one first seen; it's not used"),
            Some(_) => {}
            None => {
                self.device_pins.insert(name.clone(), key.clone());
            }
        }
        let r = self.room(room);
        if r.keys.get(&name).is_some_and(|k| k.key == key) {
            return Ok(false);
        }
        r.keys.insert(name, KeptKey { key, ts });
        Ok(true)
    }

    /// Whether a key was ever seen for `user|device` (before a post-quantum
    /// identity was, say).
    pub fn knows_device(&self, name: &str, key_b64: &str) -> bool {
        let Ok(key) = B64.decode(key_b64.trim_end_matches('=')) else { return false };
        let same = |k: &str| B64.decode(k.trim_end_matches('=')).is_ok_and(|b| b == key);
        self.device_pins.get(name).is_some_and(|k| same(k)) || self.rooms.values().any(|r| r.keys.get(name).is_some_and(|k| same(&k.key)))
    }

    /// This account's post-quantum identity seed (base64), if this device has it.
    pub fn identity(&self) -> Option<String> {
        self.identity.clone()
    }

    /// Takes this account's identity seed (from secret storage). Whether
    /// that changed anything.
    pub fn set_identity(&mut self, seed_b64: &str) -> Result<bool> {
        let seed = B64.decode(seed_b64.trim()).context("not base64")?;
        if seed.len() != 32 {
            bail!("not an ML-DSA seed");
        }
        Ok(self.identity.replace(B64.encode(&seed)).as_deref() != Some(&B64.encode(&seed)))
    }

    /// The public half of this account's identity (base64).
    pub fn identity_public(&self) -> Option<String> {
        Some(B64.encode(identity_key(self.identity.as_ref()?)?.expanded_key().verifying_key().encode()))
    }

    /// A key made from this account's identity for `purpose` (things of
    /// its own kept encrypted on the server, like bookmarks: only devices
    /// holding the identity can read them), and a short name of that
    /// identity, so a copy made under another one is told apart.
    pub fn identity_derived(&self, user: &str, purpose: &str) -> Option<(Zeroizing<[u8; 32]>, String)> {
        let seed = Zeroizing::new(B64.decode(self.identity.as_ref()?.trim_end_matches('=')).ok()?);
        let key = hkdf(&seed, &[b"account", user.as_bytes(), purpose.as_bytes()]);
        let public = B64.decode(self.identity_public()?).ok()?;
        Some((key, fingerprint(&public)))
    }

    /// This account's identity's signature on a device's published key.
    pub fn sign_device(&self, user: &str, device: &str, key_b64: &str, ts: u64) -> Option<String> {
        let sk = identity_key(self.identity.as_ref()?)?;
        let sig = sk.expanded_key().sign_deterministic(&device_message(user, device, key_b64, ts), IDENTITY_CONTEXT).ok()?;
        Some(B64.encode(sig.encode()))
    }

    /// Whether `identity` is `user`'s pinned post-quantum identity: pinned
    /// on first sight. Another one is never pinned by itself (see
    /// `identity_changes`): it's kept to show this account's person, who can
    /// accept it ([`Keyring::accept_identity`]). Also whether anything kept
    /// changed (to be saved).
    pub fn identity_pinned(&mut self, user: &str, identity: &str) -> (bool, bool) {
        match self.identity_pins.get(user) {
            Some(p) if p == identity => (true, self.identity_changes.remove(user).is_some()),
            Some(_) => {
                let new = self.identity_changes.get(user).is_none_or(|c| c != identity);
                if new {
                    self.identity_changes.insert(user.to_owned(), identity.to_owned());
                }
                (false, new)
            }
            None => {
                self.identity_pins.insert(user.to_owned(), identity.to_owned());
                (true, true)
            }
        }
    }

    /// `user`'s pinned identity and the different one that came since, if
    /// one did (both base64).
    pub fn identity_change(&self, user: &str) -> Option<(String, String)> {
        Some((self.identity_pins.get(user)?.clone(), self.identity_changes.get(user)?.clone()))
    }

    /// This account's person accepted `user`'s new identity (`identity`,
    /// as they were shown it): it's pinned. False if it isn't the one waiting.
    pub fn accept_identity(&mut self, user: &str, identity: &str) -> bool {
        if self.identity_changes.get(user).is_none_or(|c| c != identity) {
            return false;
        }
        self.identity_changes.remove(user);
        self.identity_pins.insert(user.to_owned(), identity.to_owned());
        true
    }

    /// Whether `user` has a post-quantum identity pinned: their devices then
    /// need its signature (devices seen before it aside).
    pub fn has_identity_pin(&self, user: &str) -> bool {
        self.identity_pins.contains_key(user)
    }

    /// `user`'s pinned post-quantum identity, if any.
    pub fn identity_pin(&self, user: &str) -> Option<String> {
        self.identity_pins.get(user).cloned()
    }

    /// Others' known keys in a room.
    pub fn keys(&self, room: &str) -> BTreeMap<String, Vec<u8>> {
        // Only ML-KEM-1024 keys: ML-KEM-768 ones learned before 0.41.68 get
        // nothing more.
        self.rooms.get(room).map(|r| r.keys.iter().filter_map(|(d, k)| Some((d.clone(), B64.decode(&k.key).ok().filter(|k| k.len() == PUBLIC_KEY_LEN)?))).collect()).unwrap_or_default()
    }

    pub fn announced(&self, room: &str) -> bool {
        self.rooms.get(room).is_some_and(|r| r.announced)
    }

    pub fn set_announced(&mut self, room: &str, done: bool) {
        self.room(room).announced = done;
    }

    /// The epoch to send with, and the devices among `devices`
    /// (`user|device#fingerprint`) it still has to be handed to. None when a
    /// new one is needed: a device it went to is no longer among them (its
    /// owner left, or it was removed, or its key changed), it's a week old
    /// or sealed [`EPOCH_MESSAGES`] messages, or someone new came and
    /// `newcomers_read_back` is false (the room doesn't let new members read
    /// what came before they joined).
    pub fn sending(&self, room: &str, me: &str, devices: &BTreeSet<String>, now: u64, newcomers_read_back: bool) -> Option<(String, Secret, BTreeSet<String>)> {
        let r = self.rooms.get(room)?;
        let id = r.sending.as_ref()?;
        let e = r.epochs.get(&epoch_key(me, id))?;
        // A secret that leaks opens only so much.
        if !e.to.is_subset(devices) || now.saturating_sub(e.made) > EPOCH_LIFETIME || e.sent >= EPOCH_MESSAGES {
            return None;
        }
        let new: BTreeSet<String> = devices.difference(&e.to).cloned().collect();
        let new_users = new.iter().any(|d| !e.members.contains(d.split_once('|').map_or(d.as_str(), |(u, _)| u)));
        if new_users && !newcomers_read_back {
            return None;
        }
        Some((id.clone(), secret_of(e)?, new))
    }

    /// One more message sealed with this device's `epoch`.
    pub fn count_sent(&mut self, room: &str, me: &str, epoch: &str) {
        if let Some(e) = self.room(room).epochs.get_mut(&epoch_key(me, epoch)) {
            e.sent = e.sent.saturating_add(1);
        }
    }

    /// `user` is let in on this device's `epoch` (from `me`): a newcomer
    /// handed the current secret.
    pub fn add_member(&mut self, room: &str, me: &str, epoch: &str, user: &str) {
        if let Some(e) = self.room(room).epochs.get_mut(&epoch_key(me, epoch)) {
            e.members.insert(user.to_owned());
        }
    }

    /// Makes a new epoch for `devices` (from `me`, a user id): its id and
    /// secret. It's kept (so this device reads its own messages), but only
    /// sent with once [`Keyring::start_sending`] says it was handed out.
    pub fn new_epoch(&mut self, room: &str, me: &str, devices: BTreeSet<String>, members: BTreeSet<String>, now: u64) -> (String, Secret) {
        let id = B64.encode(random::<16>());
        let secret = Secret::generate();
        let kept = KeptEpoch { secret: B64.encode(*secret.0), to: devices, members, existing: BTreeSet::new(), made: now, sent: 0 };
        self.room(room).epochs.insert(epoch_key(me, &id), kept);
        (id, secret)
    }

    /// Sends with `epoch` from now on (it reached everyone it's for).
    pub fn start_sending(&mut self, room: &str, epoch: &str) {
        self.room(room).sending = Some(epoch.to_owned());
    }

    /// Keeps an epoch handed to this device by `owner`. Whether it's new.
    pub fn keep(&mut self, room: &str, owner: &str, epoch: &str, secret: Secret, now: u64) -> bool {
        if epoch.is_empty() || epoch.len() > MAX_EPOCH_ID {
            return false;
        }
        let r = self.room(room);
        let k = epoch_key(owner, epoch);
        if r.epochs.contains_key(&k) || r.epochs.len() >= MAX_EPOCHS {
            return false;
        }
        r.epochs.insert(k, KeptEpoch { secret: B64.encode(*secret.0), to: BTreeSet::new(), members: BTreeSet::new(), existing: BTreeSet::new(), made: now, sent: 0 });
        true
    }

    /// This device's own epochs (from `me`) that `reader`
    /// (`user|device#fingerprint`) should have and wasn't handed: made
    /// while `user` was in the room. Oldest first.
    pub fn owed(&self, room: &str, me: &str, user: &str, reader: &str) -> Vec<(String, Secret)> {
        let Some(r) = self.rooms.get(room) else { return Vec::new() };
        let prefix = format!("{me}|");
        let mut out: Vec<(u64, String, Secret)> = r
            .epochs
            .iter()
            .filter(|(k, e)| k.starts_with(&prefix) && e.members.contains(user) && existed(e, user, reader) && !e.to.contains(reader))
            .filter_map(|(k, e)| Some((e.made, k[prefix.len()..].to_owned(), secret_of(e)?)))
            .collect();
        out.sort_by_key(|(made, _, _)| *made);
        out.into_iter().map(|(_, id, s)| (id, s)).collect()
    }

    /// This device's `epoch` (from `me`) again for `reader`
    /// (`user|device#fingerprint`), who asked for it: only if it was made for
    /// that very key, or while `user` was in the room.
    pub fn again(&self, room: &str, me: &str, user: &str, reader: &str, epoch: &str) -> Option<Secret> {
        let e = self.rooms.get(room)?.epochs.get(&epoch_key(me, epoch))?;
        if e.to.contains(reader) || (e.members.contains(user) && existed(e, user, reader)) { secret_of(e) } else { None }
    }

    /// Notes the devices `me`'s `epoch` was made among (see `existing`).
    pub fn set_existing(&mut self, room: &str, me: &str, epoch: &str, devices: BTreeSet<String>) {
        if let Some(e) = self.room(room).epochs.get_mut(&epoch_key(me, epoch)) {
            e.existing = devices;
        }
    }

    /// Whether `epoch` is one this device made (from `me`) in `room`.
    pub fn has_own(&self, room: &str, me: &str, epoch: &str) -> bool {
        self.rooms.get(room).is_some_and(|r| r.epochs.get(&epoch_key(me, epoch)).is_some_and(|e| e.made > 0 && !(e.to.is_empty() && e.members.is_empty())))
    }

    /// Forgets the secrets `owner` handed this device in `room` (for tests:
    /// a copy lost on the way).
    #[doc(hidden)]
    pub fn forget_epochs_of(&mut self, room: &str, owner: &str) {
        if let Some(r) = self.rooms.get_mut(room) {
            r.epochs.retain(|k, _| !k.starts_with(&format!("{owner}|")));
        }
    }

    /// Takes back [`Keyring::handed`]: the copy never left.
    pub fn unhand(&mut self, room: &str, me: &str, epoch: &str, reader: &str) {
        if let Some(e) = self.room(room).epochs.get_mut(&epoch_key(me, epoch)) {
            e.to.remove(reader);
        }
    }

    /// Notes that `reader` was handed this device's `epoch` (from `me`).
    pub fn handed(&mut self, room: &str, me: &str, epoch: &str, reader: &str) {
        if let Some(e) = self.room(room).epochs.get_mut(&epoch_key(me, epoch)) {
            e.to.insert(reader.to_owned());
        }
    }

    /// Forgets everything kept for a room left: its secrets (its messages
    /// can't be read here again), its members' keys, and its id, so an
    /// unlocked vault doesn't list every secure room ever joined. That it
    /// was made with the lock stays, as a fingerprint ([`Keyring::made`]):
    /// else a server could say this account left, and then show the room
    /// again without it.
    /// Whether there was anything.
    pub fn forget_room(&mut self, room: &str) -> bool {
        self.rooms.remove(room).is_some()
    }

    /// The secret to open `owner`'s message in `epoch` with.
    pub fn epoch(&self, room: &str, owner: &str, epoch: &str) -> Option<Secret> {
        secret_of(self.rooms.get(room)?.epochs.get(&epoch_key(owner, epoch))?)
    }
}

/// Whether `reader` (`user|device#fingerprint`) was among the devices `e`
/// was made among, or nothing was known of `user`'s devices then (an epoch
/// made before this was kept, too).
fn existed(e: &KeptEpoch, user: &str, reader: &str) -> bool {
    let name = reader.split_once('#').map_or(reader, |(n, _)| n);
    let prefix = format!("{user}|");
    !e.existing.iter().any(|d| d.starts_with(&prefix)) || e.existing.contains(name)
}

/// Whether a device's post-quantum key may be used (handed secrets): it's
/// signed by its owner's pinned identity, or its owner has no identity
/// pinned, or this very key was already known for the device. See
/// docs/SPEC.md, P6.
pub fn device_trusted(identity_pinned: bool, signed_by_pin: bool, already_known: bool) -> bool {
    signed_by_pin || !identity_pinned || already_known
}

/// ML-DSA context for identity signatures on device keys.
const IDENTITY_CONTEXT: &[u8] = b"whisker pq identity v1";

fn identity_key(seed_b64: &str) -> Option<ml_dsa::SigningKey<ml_dsa::MlDsa65>> {
    let raw = Zeroizing::new(B64.decode(seed_b64).ok()?);
    let seed = ml_dsa::Seed::try_from(raw.as_slice()).ok()?;
    Some(ml_dsa::SigningKey::<ml_dsa::MlDsa65>::from_seed(&seed))
}

/// What an identity signs for a device: its user, id, ML-KEM key and time.
fn device_message(user: &str, device: &str, key_b64: &str, ts: u64) -> Vec<u8> {
    [user.as_bytes(), device.as_bytes(), key_b64.as_bytes(), ts.to_string().as_bytes()].join(&0x1f)
}

/// A new identity seed (base64).
pub fn new_identity() -> String {
    B64.encode(random::<32>())
}

/// Whether `identity` (base64 ML-DSA-65 key) signed this device's key.
pub fn device_signed(identity: &str, sig: &str, user: &str, device: &str, key_b64: &str, ts: u64) -> bool {
    let (Ok(vk), Ok(sig)) = (B64.decode(identity), B64.decode(sig)) else { return false };
    let Ok(vk) = ml_dsa::EncodedVerifyingKey::<ml_dsa::MlDsa65>::try_from(vk.as_slice()) else { return false };
    let Ok(sig) = ml_dsa::EncodedSignature::<ml_dsa::MlDsa65>::try_from(sig.as_slice()) else { return false };
    let Some(sig) = ml_dsa::Signature::<ml_dsa::MlDsa65>::decode(&sig) else { return false };
    ml_dsa::VerifyingKey::<ml_dsa::MlDsa65>::decode(&vk).verify_with_context(&device_message(user, device, key_b64, ts), IDENTITY_CONTEXT, &sig)
}

fn secret_of(e: &KeptEpoch) -> Option<Secret> {
    let raw = Zeroizing::new(B64.decode(&e.secret).ok()?);
    Some(Secret(Zeroizing::new(raw.as_slice().try_into().ok()?)))
}

impl Default for Keyring {
    fn default() -> Self {
        Keyring::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: &str = "!r:x.org";

    #[test]
    fn a_secret_reaches_only_its_device() {
        let (alice, bob, eve) = (Keyring::new(), Keyring::new(), Keyring::new());
        let secret = Secret::generate();
        let copy = wrap(ROOM, "e1", "@a:x.org", "@b:x.org", "BOB", &bob.public_key(), &secret).unwrap();
        assert_eq!(B64.decode(&copy.kem).unwrap().len(), KEM_LEN);
        let got = unwrap(&bob.device_key().unwrap(), ROOM, "e1", "@a:x.org", &copy).unwrap();
        assert_eq!(*got.0, *secret.0);
        // Someone else's key, another room, epoch or sender: no.
        assert!(unwrap(&eve.device_key().unwrap(), ROOM, "e1", "@a:x.org", &copy).is_err());
        assert!(unwrap(&bob.device_key().unwrap(), "!other:x.org", "e1", "@a:x.org", &copy).is_err());
        assert!(unwrap(&bob.device_key().unwrap(), ROOM, "e2", "@a:x.org", &copy).is_err());
        assert!(unwrap(&bob.device_key().unwrap(), ROOM, "e1", "@e:x.org", &copy).is_err());
        // Handed to another device name: no.
        let moved = Copy { device: "EVE".into(), ..copy.clone() };
        assert!(unwrap(&bob.device_key().unwrap(), ROOM, "e1", "@a:x.org", &moved).is_err());
        let _ = alice;
    }

    #[test]
    fn messages_open_only_as_sent() {
        let secret = Secret::generate();
        let event = serde_json::json!({"type": "m.room.message", "content": {"msgtype": "m.text", "body": "meet at noon"}});
        let s = seal(ROOM, "@a:x.org", "e1", &secret, &event).unwrap();
        assert!(!s.ct.contains("noon"));
        assert_eq!(open(ROOM, "@a:x.org", &secret, &s).unwrap(), event);
        // Claimed by someone else, in another room, or changed: no.
        assert!(open(ROOM, "@e:x.org", &secret, &s).is_err());
        assert!(open("!other:x.org", "@a:x.org", &secret, &s).is_err());
        assert!(open(ROOM, "@a:x.org", &Secret::generate(), &s).is_err());
        let moved = Sealed { epoch: "e2".into(), ..s.clone() };
        assert!(open(ROOM, "@a:x.org", &secret, &moved).is_err());
        let mut ct = B64.decode(&s.ct).unwrap();
        ct[3] ^= 1;
        assert!(open(ROOM, "@a:x.org", &secret, &Sealed { ct: B64.encode(ct), ..s }).is_err());
    }

    /// Copies made for a device's ML-KEM-768 key (before 0.41.68) still
    /// open with the same seed; new ones are ML-KEM-1024. A keyring from
    /// then is moved over and says its key again everywhere.
    #[test]
    fn old_ml_kem_768_copies_still_open() {
        let mut bob = Keyring::new();
        let key = bob.device_key().unwrap();
        assert_eq!(bob.public_key().len(), PUBLIC_KEY_LEN);
        let secret = Secret::generate();
        // A copy as 0.41.67 made it.
        let ek = key.old_dk().encapsulation_key().clone();
        let (ct, shared) = ek.encapsulate();
        let recipient = device_name("@b:x.org", "BOB");
        let k = hkdf(shared.as_slice(), &wrap_info(ROOM, "e1", "@a:x.org", &recipient, true));
        let nonce: [u8; 24] = random();
        let sealed = XChaCha20Poly1305::new(&Key::from(*k)).encrypt(&XNonce::from(nonce), Payload { msg: secret.0.as_slice(), aad: recipient.as_bytes() }).unwrap();
        let mut wrapped = nonce.to_vec();
        wrapped.extend_from_slice(&sealed);
        let copy = Copy { user: "@b:x.org".into(), device: "BOB".into(), kem: B64.encode(ct.as_slice()), wrapped: B64.encode(wrapped) };
        assert_eq!(B64.decode(&copy.kem).unwrap().len(), OLD_KEM_LEN);
        assert_eq!(*unwrap(&key, ROOM, "e1", "@a:x.org", &copy).unwrap().0, *secret.0);
        // An old ML-KEM-768 key isn't learned, and isn't wrapped to.
        assert!(bob.learn_key(ROOM, "@a:x.org", "A", &B64.encode(key.old_dk().encapsulation_key().to_bytes()), 1).is_err());
        // An old keyring: announced again, once.
        bob.mark_pq(ROOM);
        bob.set_announced(ROOM, true);
        let old = bob.to_json().replace(r#","kem":1024"#, "");
        let mut back = Keyring::from_json(&old).unwrap();
        assert!(back.announced(ROOM));
        assert!(back.upgrade() && !back.announced(ROOM) && !back.upgrade());
    }

    /// An epoch is sent with for a week at most; a room left is forgotten.
    #[test]
    fn epochs_expire_and_left_rooms_are_forgotten() {
        let mut alice = Keyring::new();
        let devs: BTreeSet<String> = [device_name("@b:x.org", "BOB")].into();
        let (id, _) = alice.new_epoch(ROOM, "@a:x.org", devs.clone(), BTreeSet::new(), 1000);
        alice.start_sending(ROOM, &id);
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1000 + EPOCH_LIFETIME, true).is_some());
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1001 + EPOCH_LIFETIME, true).is_none());
        // And for EPOCH_MESSAGES messages at most.
        for _ in 0..EPOCH_MESSAGES - 1 {
            alice.count_sent(ROOM, "@a:x.org", &id);
        }
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1000, true).is_some());
        alice.count_sent(ROOM, "@a:x.org", &id);
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1000, true).is_none());
        alice.mark_pq(ROOM);
        assert!(alice.forget_room(ROOM));
        assert!(!alice.is_pq(ROOM) && alice.epoch(ROOM, "@a:x.org", &id).is_none());
        assert!(!alice.to_json().contains(ROOM));
    }

    /// An identity signs device keys; a signature checks out only for what
    /// it signed and under that identity; a changed identity is refused
    /// unless verified.
    #[test]
    fn identity_signs_device_keys() {
        let mut a = Keyring::new();
        assert!(a.sign_device("@a:x.org", "A", "key", 1).is_none(), "no identity yet");
        assert!(a.set_identity(&new_identity()).unwrap());
        let id = a.identity_public().unwrap();
        let sig = a.sign_device("@a:x.org", "A", "key", 1).unwrap();
        assert!(device_signed(&id, &sig, "@a:x.org", "A", "key", 1));
        assert!(!device_signed(&id, &sig, "@a:x.org", "B", "key", 1), "another device");
        assert!(!device_signed(&id, &sig, "@a:x.org", "A", "other", 1), "another key");
        let mut other = Keyring::new();
        other.set_identity(&new_identity()).unwrap();
        assert!(!device_signed(&other.identity_public().unwrap(), &sig, "@a:x.org", "A", "key", 1), "another identity");
        // The same seed on another device: the same identity.
        let mut sibling = Keyring::new();
        sibling.set_identity(&a.identity().unwrap()).unwrap();
        assert_eq!(sibling.identity_public(), Some(id.clone()));
        // Pinned on first sight; another one never by itself, only once
        // accepted (and only the one shown).
        let mut b = Keyring::new();
        let new = other.identity_public().unwrap();
        assert!(!b.has_identity_pin("@a:x.org"));
        assert_eq!(b.identity_pinned("@a:x.org", &id), (true, true));
        assert_eq!(b.identity_pinned("@a:x.org", &id), (true, false));
        assert_eq!(b.identity_pinned("@a:x.org", &new), (false, true));
        assert_eq!(b.identity_pinned("@a:x.org", &new), (false, false));
        assert_eq!(b.identity_pin("@a:x.org"), Some(id.clone()));
        assert_eq!(b.identity_change("@a:x.org"), Some((id.clone(), new.clone())));
        let kept = Keyring::from_json(&b.to_json()).unwrap();
        assert_eq!(kept.identity_change("@a:x.org"), Some((id.clone(), new.clone())));
        assert!(!b.accept_identity("@a:x.org", &id), "only the one waiting");
        assert!(b.accept_identity("@a:x.org", &new));
        assert_eq!(b.identity_pin("@a:x.org"), Some(new.clone()));
        assert_eq!(b.identity_change("@a:x.org"), None);
        assert_eq!(b.identity_pinned("@a:x.org", &new), (true, false));
        assert!(Keyring::from_json(&b.to_json()).unwrap().has_identity_pin("@a:x.org"));
        assert_eq!(Keyring::from_json(&a.to_json()).unwrap().identity_public(), Some(id));
    }

    /// A member whose key turned up after a secret was made is owed it;
    /// someone who came later, or a device already handed it, isn't.
    #[test]
    fn members_whose_keys_come_later_are_owed_earlier_secrets() {
        let mut alice = Keyring::new();
        let members: BTreeSet<String> = ["@a:x.org".to_owned(), "@b:x.org".to_owned()].into();
        let (first, _) = alice.new_epoch(ROOM, "@a:x.org", BTreeSet::new(), members.clone(), 1);
        let (second, _) = alice.new_epoch(ROOM, "@a:x.org", BTreeSet::new(), members, 2);
        let bob = "@b:x.org|BOB#fp";
        let ids: Vec<String> = alice.owed(ROOM, "@a:x.org", "@b:x.org", bob).into_iter().map(|(i, _)| i).collect();
        assert_eq!(ids, [first.clone(), second.clone()], "oldest first");
        alice.handed(ROOM, "@a:x.org", &first, bob);
        let ids: Vec<String> = alice.owed(ROOM, "@a:x.org", "@b:x.org", bob).into_iter().map(|(i, _)| i).collect();
        assert_eq!(ids, [second]);
        assert!(alice.owed(ROOM, "@a:x.org", "@c:x.org", "@c:x.org|C#fp").is_empty(), "joined later");
        // Someone else's secrets aren't this device's to hand out.
        alice.keep(ROOM, "@b:x.org", "theirs", Secret::generate(), 3);
        assert!(alice.owed(ROOM, "@a:x.org", "@b:x.org", bob).iter().all(|(i, _)| i != "theirs"));
        // Kept across a restart.
        let back = Keyring::from_json(&alice.to_json()).unwrap();
        assert_eq!(back.owed(ROOM, "@a:x.org", "@b:x.org", bob).len(), 1);
        // Made among Bob's devices then: one of those is owed it, a device
        // that turned up since (forged, say) isn't, even when it asks.
        let (third, _) = alice.new_epoch(ROOM, "@a:x.org", BTreeSet::new(), ["@b:x.org".to_owned()].into(), 4);
        alice.set_existing(ROOM, "@a:x.org", &third, ["@b:x.org|BOB".to_owned(), "@b:x.org|OLD".to_owned()].into());
        assert!(alice.owed(ROOM, "@a:x.org", "@b:x.org", "@b:x.org|OLD#fp").iter().any(|(i, _)| *i == third));
        assert!(alice.owed(ROOM, "@a:x.org", "@b:x.org", "@b:x.org|NEW#fp").iter().all(|(i, _)| *i != third));
        assert!(alice.again(ROOM, "@a:x.org", "@b:x.org", "@b:x.org|NEW#fp", &third).is_none());
        assert!(alice.again(ROOM, "@a:x.org", "@b:x.org", "@b:x.org|OLD#fp", &third).is_some());
        assert!(Keyring::from_json(&alice.to_json()).unwrap().again(ROOM, "@a:x.org", "@b:x.org", "@b:x.org|NEW#fp", &third).is_none());
    }

    #[test]
    fn epochs_are_kept_and_change_with_who_reads() {
        let mut alice = Keyring::new();
        let mut bob = Keyring::new();
        let devs: BTreeSet<String> = [device_name("@b:x.org", "BOB")].into();
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1, true).is_none());
        let (id, secret) = alice.new_epoch(ROOM, "@a:x.org", devs.clone(), BTreeSet::new(), 1);
        // Not sent with until it was handed out.
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1, true).is_none());
        alice.start_sending(ROOM, &id);
        assert!(alice.sending(ROOM, "@a:x.org", &devs, 1, true).is_some_and(|(i, _, new)| i == id && new.is_empty()));
        // Someone new in the room: handed the current one where newcomers
        // may read back, a new one is needed where they may not.
        let more: BTreeSet<String> = [device_name("@b:x.org", "BOB"), device_name("@c:x.org", "C")].into();
        assert!(alice.sending(ROOM, "@a:x.org", &more, 1, false).is_none());
        assert!(alice.sending(ROOM, "@a:x.org", &more, 1, true).is_some_and(|(i, _, new)| i == id && new == [device_name("@c:x.org", "C")].into()));
        // A new device of someone already in: handed it either way.
        alice.add_member(ROOM, "@a:x.org", &id, "@b:x.org");
        let phone: BTreeSet<String> = [device_name("@b:x.org", "BOB"), device_name("@b:x.org", "PHONE")].into();
        assert!(alice.sending(ROOM, "@a:x.org", &phone, 1, false).is_some());
        // Someone gone: a new one.
        assert!(alice.sending(ROOM, "@a:x.org", &BTreeSet::new(), 1, true).is_none());
        // Handed over, kept, opened; only for its owner's messages.
        let copy = wrap(ROOM, &id, "@a:x.org", "@b:x.org", "BOB", &bob.public_key(), &secret).unwrap();
        let got = unwrap(&bob.device_key().unwrap(), ROOM, &id, "@a:x.org", &copy).unwrap();
        // Someone else claiming the same id first doesn't block the real one.
        assert!(bob.keep(ROOM, "@c:x.org", &id, Secret::generate(), 2));
        assert!(bob.keep(ROOM, "@a:x.org", &id, got, 2));
        assert!(!bob.keep(ROOM, "@a:x.org", &id, Secret::generate(), 3), "replaced");
        let a = bob.epoch(ROOM, "@a:x.org", &id).unwrap();
        assert_eq!(*a.0, *secret.0);
        assert!(bob.epoch(ROOM, "@d:x.org", &id).is_none());
        assert!(!bob.keep(ROOM, "@a:x.org", &"x".repeat(65), Secret::generate(), 3), "an overlong id");
        // Kept across a restart.
        let back = Keyring::from_json(&bob.to_json()).unwrap();
        assert_eq!(back.public_key(), bob.public_key());
        let s = seal(ROOM, "@a:x.org", &id, &alice.epoch(ROOM, "@a:x.org", &id).unwrap(), &serde_json::json!({"x": 1})).unwrap();
        assert!(open(ROOM, "@a:x.org", &back.epoch(ROOM, "@a:x.org", &id).unwrap(), &s).is_ok());
        // Keys learned must be real keys; the first one seen for a device
        // stays, in every room, whatever time a later one claims.
        let (k1, k2) = (B64.encode(alice.public_key()), B64.encode(Keyring::new().public_key()));
        assert!(bob.learn_key(ROOM, "@a:x.org", "A", &k1, 10).unwrap());
        assert!(!bob.learn_key(ROOM, "@a:x.org", "A", &k1, 11).unwrap());
        assert!(bob.learn_key(ROOM, "@a:x.org", "A", &k2, 20).is_err(), "a swapped key was taken");
        assert!(bob.learn_key("!other:x.org", "@a:x.org", "A", &k2, 30).is_err(), "a swapped key was taken in another room");
        assert!(bob.learn_key("!other:x.org", "@a:x.org", "A", &k1, 30).unwrap());
        assert_eq!(bob.keys(ROOM)[&device_name("@a:x.org", "A")], alice.public_key());
        assert!(bob.learn_key(ROOM, "@a:x.org", "B", &B64.encode([0u8; 10]), 30).is_err());
        // Kept across a restart.
        assert!(Keyring::from_json(&bob.to_json()).unwrap().learn_key(ROOM, "@a:x.org", "A", &k2, 40).is_err());
        // Once a room has the lock, it keeps it.
        assert!(!bob.is_pq(ROOM) && bob.mark_pq(ROOM) && !bob.mark_pq(ROOM) && bob.is_pq(ROOM));
        // A mark the creation event contradicts is taken back, once.
        assert!(bob.unmark_pq(ROOM) && !bob.is_pq(ROOM) && !bob.unmark_pq(ROOM));
        assert!(!bob.unmark_pq("!never:x.org"));
        bob.mark_pq(ROOM);
        // An identity as first seen is pinned; a new one only once verified.
        assert!(bob.pinned("@a:x.org", "M1", false));
        assert!(!bob.pinned("@a:x.org", "M2", false));
        assert!(bob.pinned("@a:x.org", "M2", true));
        assert!(bob.pinned("@a:x.org", "M2", false));
    }
}
