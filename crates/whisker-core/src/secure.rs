//! Secure rooms (see docs/SECURE_ROOMS.md): rooms made with Whisker's
//! post-quantum lock and/or hidden name and topic. This moves the
//! [`crate::pq`] keys through the room and seals and opens its events.
//!
//! Everything sent in a room with the lock goes through [`send`], and
//! everything read from it through [`take`]. Nothing is ever sent there
//! unsealed: without a room secret to seal with, the send fails. What
//! arrives unsealed is shown as such, never as an ordinary message.

use crate::pq::{self, Keyring};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use matrix_sdk::config::RequestConfig;
use matrix_sdk::deserialized_responses::{EncryptionInfo, VerificationLevel, VerificationState};
use matrix_sdk::ruma::events::AnySyncTimelineEvent;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, RoomId, TransactionId, UserId};
use matrix_sdk::{Client, Room, RoomMemberships};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

/// Marks a secure room, in its (unchangeable) creation content.
pub const CREATE_KEY: &str = "org.whisker.secure";
/// Copies of an epoch per event: each is about 1.6 kB, and events must
/// stay well under the server's 64 kB once Megolm has encrypted them.
const COPIES_PER_EVENT: usize = 16;

/// How a room was made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Kind {
    /// The post-quantum lock on every event (Whisker only).
    pub pq: bool,
    /// The name and topic as encrypted state (MSC4362).
    pub hidden_state: bool,
}

impl Kind {
    pub fn any(self) -> bool {
        self.pq || self.hidden_state
    }

    /// For the room's creation content.
    pub fn creation(self) -> Value {
        json!({ "v": pq::VERSION, "pq": self.pq, "state": self.hidden_state })
    }

    fn from_creation(content: &Value) -> Kind {
        let s = &content[CREATE_KEY];
        Kind { pq: s["pq"].as_bool() == Some(true), hidden_state: s["state"].as_bool() == Some(true) }
    }
}

/// A device's keys and where to save them.
struct Ring {
    keys: Mutex<Keyring>,
    save: Box<dyn Fn(&str) + Send + Sync>,
    /// Called when a room got a new secret: its waiting messages can be
    /// read now.
    unlocked: Box<dyn Fn(&RoomId) + Send + Sync>,
}

impl Ring {
    /// Saves what's kept now. Handed over while still locked, so a later
    /// change is never overtaken by an earlier one.
    fn persist(&self) {
        let keys = self.keys.lock().unwrap();
        (self.save)(&keys.to_json());
    }
}

static RINGS: LazyLock<Mutex<HashMap<String, Arc<Ring>>>> = LazyLock::new(Default::default);
static KINDS: LazyLock<Mutex<HashMap<OwnedRoomId, Kind>>> = LazyLock::new(Default::default);

fn me(client: &Client) -> Option<(String, String)> {
    Some((client.user_id()?.to_string(), client.device_id()?.to_string()))
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Gives this account's device its keys (`saved`: as saved before; else
/// new ones). `save` is called with what to keep whenever it changes.
/// Saved keys that don't read aren't replaced: secure rooms stay locked on
/// this device instead, so nothing kept is lost.
pub fn install(client: &Client, saved: Option<&str>, save: impl Fn(&str) + Send + Sync + 'static, unlocked: impl Fn(&RoomId) + Send + Sync + 'static) {
    let Some((user, device)) = me(client) else { return };
    let (keys, fresh) = match saved.map(Keyring::from_json) {
        Some(Ok(k)) => (k, false),
        Some(Err(e)) => {
            tracing::error!("this device's keys for secure rooms couldn't be read ({e}); they're left as they are, and secure rooms stay locked here");
            return;
        }
        None => (Keyring::new(), true),
    };
    let ring = Arc::new(Ring { keys: Mutex::new(keys), save: Box::new(save), unlocked: Box::new(unlocked) });
    if fresh {
        ring.persist();
    }
    RINGS.lock().unwrap().insert(pq::device_name(&user, &device), ring);
}

/// Lets go of an account's keys (signed out).
pub fn forget(client: &Client) {
    if let Some((user, device)) = me(client) {
        RINGS.lock().unwrap().remove(&pq::device_name(&user, &device));
    }
}

fn ring(client: &Client) -> Result<Arc<Ring>> {
    let (user, device) = me(client).context("not logged in")?;
    RINGS.lock().unwrap().get(&pq::device_name(&user, &device)).cloned().context("this device's keys for secure rooms aren't loaded")
}

/// How a room was made (from its creation event; remembered). A room
/// whose creation event isn't known yet counts as an ordinary one, unless
/// it was seen to have the lock before.
pub async fn kind(room: &Room) -> Kind {
    match known_kind(room).await {
        Ok(k) => k,
        Err(_) => Kind { pq: seen_pq(room), hidden_state: false },
    }
}

fn seen_pq(room: &Room) -> bool {
    ring(&room.client()).is_ok_and(|r| r.keys.lock().unwrap().is_pq(room.room_id().as_str()))
}

fn mark_pq(room: &Room) {
    if let Ok(r) = ring(&room.client()) {
        let news = r.keys.lock().unwrap().mark_pq(room.room_id().as_str());
        if news {
            r.persist();
        }
    }
}

/// [`kind`], or an error when the creation event can't be read: what's
/// sent must never go out unsealed, or a name in plain text, because of
/// that. Only the joined room's own state counts (an invitation's is made
/// by the inviter's server), and a room once seen with the lock keeps it.
pub async fn known_kind(room: &Room) -> Result<Kind> {
    let cached = KINDS.lock().unwrap().get(room.room_id()).copied();
    let mut k = match cached {
        Some(k) => k,
        None => {
            use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState as S;
            use matrix_sdk::ruma::events::StateEventType;
            let raw = room.get_state_event(StateEventType::RoomCreate, "").await?.context("the room's creation event isn't known yet")?;
            let S::Sync(r) = &raw else { bail!("only an invitation's account of the room is known") };
            let v = serde_json::from_str::<Value>(r.json().get())?;
            let k = Kind::from_creation(&v["content"]);
            KINDS.lock().unwrap().insert(room.room_id().to_owned(), k);
            k
        }
    };
    if k.pq {
        mark_pq(room);
    } else if seen_pq(room) {
        k.pq = true;
    }
    Ok(k)
}

/// Notes how a room was made, as it's created (before its state syncs).
pub fn note_kind(room: &Room, k: Kind) {
    KINDS.lock().unwrap().insert(room.room_id().to_owned(), k);
    if k.pq {
        mark_pq(room);
    }
}

/// Sends an event: sealed with the post-quantum lock in a room that has
/// it, else as it is (Megolm encrypts it in an encrypted room either way).
pub async fn send(room: &Room, event_type: &str, content: Value, txn: Option<&TransactionId>, config: Option<RequestConfig>) -> Result<OwnedEventId> {
    // An encrypted room's kind must be known first: a secure room's event
    // must never go out unsealed because its creation event wasn't read.
    let encrypted = room.latest_encryption_state().await.map(|s| s.is_encrypted()).unwrap_or(true);
    let pq = if encrypted { known_kind(room).await.context("couldn't check how this room was made")?.pq } else { kind(room).await.pq };
    let (event_type, content) = if pq { (pq::MESSAGE_TYPE.to_owned(), seal(room, event_type, content).await?) } else { (event_type.to_owned(), content) };
    let mut req = room.send_raw(&event_type, content);
    if let Some(t) = txn {
        req = req.with_transaction_id(t);
    }
    if let Some(c) = config {
        req = req.with_request_config(c);
    }
    Ok(req.await?.response.event_id)
}

/// [`send`] for a typed event content.
pub async fn send_content<C>(room: &Room, content: C, txn: Option<&TransactionId>, config: Option<RequestConfig>) -> Result<OwnedEventId>
where
    C: matrix_sdk::ruma::events::MessageLikeEventContent + serde::Serialize,
{
    let event_type = content.event_type().to_string();
    send(room, &event_type, serde_json::to_value(&content)?, txn, config).await
}

/// The sealed content of an event, ready to send.
async fn seal(room: &Room, event_type: &str, content: Value) -> Result<Value> {
    if !room.latest_encryption_state().await.map(|s| s.is_encrypted()).unwrap_or(false) {
        bail!("a secure room must be encrypted");
    }
    let (epoch, secret) = sending_epoch(room).await?;
    let me = room.own_user_id().to_string();
    let relates = content.get("m.relates_to").cloned();
    let sealed = pq::seal(room.room_id().as_str(), &me, &epoch, &secret, &json!({ "type": event_type, "content": content }))?;
    let mut out = serde_json::to_value(sealed)?;
    // Threads, replies, edits and reactions are grouped by the server:
    // outside, as plain Megolm has them.
    if let Some(r) = relates {
        out["m.relates_to"] = r;
    }
    Ok(out)
}

/// Whether Megolm says the event came from `user` (any of their devices
/// with an unbroken link to them, not a key from backup or elsewhere).
fn from_user(info: Option<&EncryptionInfo>, user: &str) -> bool {
    let Some(i) = info else { return false };
    i.sender.as_str() == user
        && i.forwarder.is_none()
        && !matches!(i.verification_state, VerificationState::Unverified(VerificationLevel::MismatchedSender | VerificationLevel::None(_)))
}

/// Whether Megolm says an event came from `user`'s device `device`, one
/// cross-signed by its owner.
fn from_device(info: Option<&EncryptionInfo>, user: &str, device: &str) -> bool {
    let Some(i) = info else { return false };
    i.sender.as_str() == user
        && i.sender_device.as_deref().map(|d| d.as_str()) == Some(device)
        && i.forwarder.is_none()
        && matches!(i.verification_state, VerificationState::Verified | VerificationState::Unverified(VerificationLevel::UnverifiedIdentity))
}

/// Whether `user`'s cross-signing identity can be trusted with the room's
/// secrets: verified, or the one first seen (a reset nobody approved, as a
/// server could make, isn't).
async fn trusted_owner(client: &Client, ring: &Ring, user: &UserId) -> bool {
    let Ok(Some(identity)) = client.encryption().get_user_identity(user).await else { return false };
    if identity.has_verification_violation() {
        return false;
    }
    let Some(master) = identity.master_key().get_first_key().map(|k| k.to_base64()) else { return false };
    let ok = ring.keys.lock().unwrap().pinned(user.as_str(), &master, identity.is_verified());
    if ok {
        ring.persist();
    } else {
        tracing::warn!("{user}'s cross-signing identity changed and wasn't verified: their devices don't get secure rooms' secrets");
    }
    ok
}

/// Says this device's key in the room, once (again after someone new
/// turns up, since they can't see what was said before they came).
pub async fn announce(room: &Room) -> Result<()> {
    if !kind(room).await.pq {
        return Ok(());
    }
    let ring = ring(&room.client())?;
    let room_id = room.room_id().as_str();
    let key = {
        let k = ring.keys.lock().unwrap();
        if k.announced(room_id) {
            return Ok(());
        }
        k.public_key()
    };
    let device = room.client().device_id().context("not logged in")?.to_string();
    let content = json!({ "v": pq::VERSION, "device_id": device, "key": B64.encode(key) });
    room.send_raw(pq::DEVICE_TYPE, content).with_request_config(crate::timeline::send_config()).await?;
    ring.keys.lock().unwrap().set_announced(room_id, true);
    ring.persist();
    Ok(())
}

/// This account joined (again) a room: its key is said there again, for
/// those who came while it was away.
pub fn joined(room: &Room) {
    if let Ok(r) = ring(&room.client())
        && r.keys.lock().unwrap().is_pq(room.room_id().as_str())
    {
        r.keys.lock().unwrap().set_announced(room.room_id().as_str(), false);
        r.persist();
    }
}

/// The devices that should be able to read what's sent now, as
/// `user|device#fingerprint`: members' (joined and invited) devices with a
/// known key, each cross-signed by an owner identity that can be trusted.
/// Not this device.
async fn readers(room: &Room, ring: &Ring) -> Result<BTreeSet<String>> {
    let client = room.client();
    let enc = client.encryption();
    let (me_user, me_device) = me(&client).context("not logged in")?;
    let known = ring.keys.lock().unwrap().keys(room.room_id().as_str());
    let mut out = BTreeSet::new();
    for member in room.members(RoomMemberships::JOIN | RoomMemberships::INVITE).await? {
        let user = member.user_id();
        let theirs: Vec<(&String, &Vec<u8>)> = known.iter().filter(|(n, _)| n.split_once('|').is_some_and(|(u, d)| u == user.as_str() && !(u == me_user && d == me_device))).collect();
        if theirs.is_empty() || !trusted_owner(&client, ring, user).await {
            continue;
        }
        let devices = enc.get_user_devices(user).await?;
        for (name, key) in theirs {
            let (_, d) = name.split_once('|').expect("filtered above");
            let Some(dev) = devices.get(&matrix_sdk::ruma::OwnedDeviceId::from(d)) else { continue };
            if dev.is_blacklisted() || !dev.is_cross_signed_by_owner() {
                continue;
            }
            out.insert(format!("{name}#{}", pq::fingerprint(key)));
        }
    }
    Ok(out)
}

/// The epoch this device sends with: the current one while it went to
/// exactly the devices (and keys) that should read now, else a new one,
/// sent with only once every copy of it is out.
async fn sending_epoch(room: &Room) -> Result<(String, pq::Secret)> {
    announce(room).await?;
    let ring = ring(&room.client())?;
    let room_id = room.room_id().as_str();
    let me = room.own_user_id().to_string();
    let readers = readers(room, &ring).await?;
    if let Some(e) = ring.keys.lock().unwrap().sending(room_id, &me, &readers) {
        return Ok(e);
    }
    let device = room.client().device_id().context("not logged in")?.to_string();
    let known = ring.keys.lock().unwrap().keys(room_id);
    let (epoch, secret) = ring.keys.lock().unwrap().new_epoch(room_id, &me, readers.clone(), now());
    ring.persist();
    let mut copies = Vec::new();
    for reader in &readers {
        let name = reader.split_once('#').map_or(reader.as_str(), |(n, _)| n);
        let (u, d) = name.split_once('|').context("a broken device name")?;
        let key = known.get(name).context("a device's key went missing")?;
        copies.push(pq::wrap(room_id, &epoch, &me, u, d, key, &secret)?);
    }
    for chunk in copies.chunks(COPIES_PER_EVENT) {
        let content = json!({ "v": pq::VERSION, "epoch": epoch, "sender_device": device, "to": chunk });
        room.send_raw(pq::KEYS_TYPE, content).with_request_config(crate::timeline::send_config()).await.context("couldn't hand out the room secret")?;
    }
    ring.keys.lock().unwrap().start_sending(room_id, &epoch);
    ring.persist();
    tracing::info!("new post-quantum room secret in {room_id} for {} devices", readers.len());
    Ok((epoch, secret))
}

/// An event read from a room, as [`take`] leaves it.
pub enum Taken {
    /// Not a secure-room event: as it was.
    Plain,
    /// A sealed event, opened: the event inside (same id, sender and time).
    Opened(Raw<AnySyncTimelineEvent>),
    /// A sealed event whose room secret this device doesn't have (yet).
    Waiting,
    /// A key or secret handed out (used), or something not to show.
    Used,
    /// A message sent in a room with the lock without it: shown as such.
    Unsealed,
}

/// Body shown for a sealed message that can't be opened yet.
pub const WAITING: &str = "🔒 Waiting for this message's post-quantum key";
/// Body shown for a message that came without the room's lock.
pub const UNSEALED: &str = "⚠ This message came without this room's post-quantum lock (sent from another app, or put in by a server), so it isn't shown.";

/// Message types shown in a room (the rest of a room with the lock's
/// unsealed events, reactions, votes and calls, are left out).
const SHOWN: &[&str] = &["m.room.message", "m.sticker", crate::timeline::HIDDEN_TYPE, "org.matrix.msc3381.poll.start", "m.poll.start"];
/// Types that are only ever sent sealed in a room with the lock.
const SEALED_ONLY: &[&str] = &["m.reaction", "org.matrix.msc3381.poll.response", "org.matrix.msc3381.poll.end", "m.poll.response", "m.poll.end", "m.call.invite", "m.call.candidates", "m.call.answer", "m.call.hangup", "m.call.reject", "m.call.select_answer", "m.call.negotiate"];

fn notice_for_others(content: &Value) -> bool {
    content["msgtype"] == "m.notice" && content["body"] == crate::rooms::SECURE_NOTICE
}

/// Whether a message is a room with the lock's notice, sent unsealed for
/// other apps.
pub fn is_notice_for_others(content: &matrix_sdk::ruma::events::room::message::RoomMessageEventContent) -> bool {
    serde_json::to_value(content).is_ok_and(|v| notice_for_others(&v))
}

/// Reads a secure room's own events: keys are learned, secrets kept, and
/// sealed events opened. `info` is what Megolm said about the event.
pub async fn take(room: &Room, raw: &Raw<AnySyncTimelineEvent>, info: Option<&EncryptionInfo>) -> Taken {
    let Ok(v) = serde_json::from_str::<Value>(raw.json().get()) else { return Taken::Plain };
    let Some(ty) = v["type"].as_str() else { return Taken::Plain };
    let ours = [pq::MESSAGE_TYPE, pq::KEYS_TYPE, pq::DEVICE_TYPE].contains(&ty);
    // State never travels sealed: a state event claiming to be is ignored.
    if ours && v.get("state_key").is_some() {
        return Taken::Used;
    }
    if !ours {
        if !kind(room).await.pq || v.get("state_key").is_some() {
            return Taken::Plain;
        }
        // A room with the lock: what's unsealed isn't shown as a message,
        // but its creator's notice for other apps is.
        if ty == "m.room.message" && notice_for_others(&v["content"]) {
            return Taken::Plain;
        }
        // Removed: nothing left to show either way.
        if v["unsigned"].get("redacted_because").is_some() {
            return Taken::Plain;
        }
        return if SHOWN.contains(&ty) {
            Taken::Unsealed
        } else if SEALED_ONLY.contains(&ty) {
            Taken::Used
        } else {
            Taken::Plain
        };
    }
    mark_pq(room);
    let sender = v["sender"].as_str().unwrap_or_default();
    let ts = v["origin_server_ts"].as_u64().unwrap_or(0);
    let content = &v["content"];
    // Deleted: an empty husk, handled as the deletion it is.
    if ty == pq::MESSAGE_TYPE && content.get("ct").is_none() {
        return Taken::Plain;
    }
    let Ok(ring) = ring(&room.client()) else { return if ty == pq::MESSAGE_TYPE { Taken::Waiting } else { Taken::Used } };
    let room_id = room.room_id().as_str();
    match ty {
        pq::DEVICE_TYPE => {
            let (Some(device), Some(key)) = (content["device_id"].as_str(), content["key"].as_str()) else { return Taken::Used };
            if !from_device(info, sender, device) {
                tracing::debug!("a post-quantum key in {room_id} said to be {sender}'s {device} isn't vouched for; not used");
                return Taken::Used;
            }
            if Some(sender) == room.client().user_id().map(|u| u.as_str()) && Some(device) == room.client().device_id().map(|d| d.as_str()) {
                return Taken::Used;
            }
            let new = ring.keys.lock().unwrap().learn_key(room_id, sender, device, key, ts);
            match new {
                Ok(true) => {
                    // Someone new (or a new key): they can't see this
                    // device's key from before, so it's said again.
                    ring.keys.lock().unwrap().set_announced(room_id, false);
                    ring.persist();
                    let room = room.clone();
                    tokio::spawn(async move {
                        if let Err(e) = announce(&room).await {
                            tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                        }
                    });
                }
                Ok(false) => {}
                Err(e) => tracing::debug!("a broken post-quantum key from {sender}: {e:#}"),
            }
            Taken::Used
        }
        pq::KEYS_TYPE => {
            let (Some(epoch), Some(from_device_id)) = (content["epoch"].as_str(), content["sender_device"].as_str()) else { return Taken::Used };
            if !from_device(info, sender, from_device_id) {
                tracing::debug!("a room secret in {room_id} said to be from {sender}'s {from_device_id} isn't vouched for; not used");
                return Taken::Used;
            }
            let Some((my_user, my_device)) = me(&room.client()) else { return Taken::Used };
            let Ok(copies) = serde_json::from_value::<Vec<pq::Copy>>(content["to"].clone()) else { return Taken::Used };
            let Some(copy) = copies.iter().find(|c| c.user == my_user && c.device == my_device) else { return Taken::Used };
            let Ok(key) = ring.keys.lock().unwrap().device_key() else { return Taken::Used };
            match pq::unwrap(&key, room_id, epoch, sender, copy) {
                Ok(secret) => {
                    let new = ring.keys.lock().unwrap().keep(room_id, sender, epoch, secret, now());
                    if new {
                        ring.persist();
                        (ring.unlocked)(room.room_id());
                    }
                }
                Err(e) => tracing::warn!("a room secret from {sender} in {room_id} didn't open: {e:#}"),
            }
            Taken::Used
        }
        _ => {
            // Megolm must say who sent it: a server can't put a sealed
            // message in someone else's name, nor a member replay another's.
            if !from_user(info, sender) {
                tracing::warn!("a sealed message in {room_id} said to be from {sender} doesn't come from them; not shown");
                return Taken::Unsealed;
            }
            let Ok(sealed) = serde_json::from_value::<pq::Sealed>(content.clone()) else { return Taken::Waiting };
            let Some(secret) = ring.keys.lock().unwrap().epoch(room_id, sender, &sealed.epoch) else { return Taken::Waiting };
            let inner = match pq::open(room_id, sender, &secret, &sealed) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("a sealed message from {sender} in {room_id} didn't open: {e:#}");
                    return Taken::Waiting;
                }
            };
            let (Some(inner_type), Some(inner_content)) = (inner["type"].as_str(), inner.get("content").filter(|c| c.is_object())) else { return Taken::Waiting };
            // Keys never travel sealed; something saying so is ignored.
            if [pq::MESSAGE_TYPE, pq::KEYS_TYPE, pq::DEVICE_TYPE].contains(&inner_type) {
                return Taken::Used;
            }
            let mut ev = v.clone();
            ev["type"] = json!(inner_type);
            ev["content"] = inner_content.clone();
            match Raw::from_json_string(ev.to_string()) {
                Ok(r) => Taken::Opened(r),
                Err(_) => Taken::Waiting,
            }
        }
    }
}

/// [`take`] for an event fetched on its own: the event inside a sealed one
/// (or the event itself), or why it can't be read.
pub async fn opened(room: &Room, ev: &matrix_sdk::deserialized_responses::TimelineEvent) -> Result<Raw<AnySyncTimelineEvent>> {
    let raw = ev.raw().clone();
    match take(room, &raw, ev.encryption_info().map(|i| &**i)).await {
        Taken::Plain => Ok(raw),
        Taken::Opened(r) => Ok(r),
        Taken::Waiting => Err(anyhow!("this device doesn't have that message's post-quantum key")),
        Taken::Unsealed => Err(anyhow!("that message came without this room's post-quantum lock")),
        Taken::Used => Err(anyhow!("that isn't a message")),
    }
}

/// How many of the room's members' devices can't read it (no Whisker key
/// seen, or not vouched for by their owner).
pub async fn unreadable_devices(room: &Room) -> Result<usize> {
    let ring = ring(&room.client())?;
    let readers = readers(room, &ring).await?;
    let enc = room.client().encryption();
    let (me_user, me_device) = me(&room.client()).context("not logged in")?;
    let mut all: usize = 0;
    for member in room.members(RoomMemberships::JOIN | RoomMemberships::INVITE).await? {
        for d in enc.get_user_devices(member.user_id()).await?.devices() {
            if member.user_id().as_str() == me_user && d.device_id().as_str() == me_device {
                continue;
            }
            all += 1;
        }
    }
    Ok(all.saturating_sub(readers.len()))
}
