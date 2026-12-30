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
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, TransactionId, UserId};
use matrix_sdk::{Client, Room, RoomMemberships};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

/// Marks a secure room, in its (unchangeable) creation content.
pub const CREATE_KEY: &str = "org.whisker.secure";
/// Most devices a room secret is handed to (each gets a to-device message
/// of about 2.2 kB, once per secret): past that the padlock is refused.
const MAX_READERS: usize = 1000;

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
static KINDS: LazyLock<Mutex<HashMap<(OwnedUserId, OwnedRoomId), Kind>>> = LazyLock::new(Default::default);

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
        Some(Ok(mut k)) => {
            let moved = k.upgrade();
            (k, moved)
        }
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

/// Everything this module remembers about rooms, people and events,
/// forgotten (the last vault was locked): keys, which rooms have the lock,
/// whose published keys were checked, what was asked and answered.
pub fn forget_all() {
    RINGS.lock().unwrap().clear();
    KINDS.lock().unwrap().clear();
    LOCK_OFF.lock().unwrap().clear();
    SEALED.lock().unwrap().clear();
    RETRYING.lock().unwrap().clear();
    CONTROL_SENT.lock().unwrap().clear();
    HIDDEN_UNREAD.lock().unwrap().clear();
    ASKED.lock().unwrap().clear();
    ANSWERED.lock().unwrap().clear();
    HANDING.lock().unwrap().clear();
    UNDECRYPTED.lock().unwrap().clear();
    PUBLISHED.lock().unwrap().clear();
    PUBLISHED_HERE.lock().unwrap().clear();
    KEYS_ASKED.lock().unwrap().clear();
    KEYS_OFFERED.lock().unwrap().clear();
    LOOKED.lock().unwrap().clear();
    MEMBERS_ASKED.lock().unwrap().clear();
}

/// Lets go of an account's keys (signed out, or its vault locked).
pub fn forget(client: &Client) {
    if let Some((user, device)) = me(client) {
        RINGS.lock().unwrap().remove(&pq::device_name(&user, &device));
        ASKED.lock().unwrap().retain(|k, _| k.0 != pq::device_name(&user, &device));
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
    ring(&room.client()).is_ok_and(|r| {
        let keys = r.keys.lock().unwrap();
        keys.is_pq(room.room_id().as_str()) || keys.made(room.room_id().as_str()).0
    })
}

/// This account and the room: what's remembered of a room for one account
/// never decides for another.
fn mine(room: &Room) -> (OwnedUserId, OwnedRoomId) {
    (room.own_user_id().to_owned(), room.room_id().to_owned())
}

/// What a creation event says (`said`), held against what this device saw
/// one say before. A room can't be made twice, so the lock and a hidden
/// name only ever count as added: a server that shows the room again
/// without them isn't believed. The kind to go by, and whether there's
/// something new to save.
fn settle(keys: &mut Keyring, room: &str, said: Kind) -> (Kind, bool) {
    let (locked, hidden) = keys.made(room);
    let k = Kind { pq: said.pq || locked, hidden_state: said.hidden_state || hidden };
    let news = keys.note_made(room, k.pq, k.hidden_state);
    // A mark no creation event ever stood behind (Whisker up to 0.41.71
    // marked a room on any post-quantum event seen there) gives way to the
    // creation event: rooms made without the lock were hiding every message
    // as "came without the lock".
    let moved = if k.pq { keys.mark_pq(room) } else { keys.unmark_pq(room) };
    (k, news || moved)
}

/// [`kind`], or an error when the creation event can't be read: what's
/// sent must never go out unsealed, or a name in plain text, because of
/// that. Only the joined room's own state counts (an invitation's is made
/// by the inviter's server).
pub async fn known_kind(room: &Room) -> Result<Kind> {
    let cached = KINDS.lock().unwrap().get(&mine(room)).copied();
    let said = match cached {
        Some(k) => k,
        None => {
            use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState as S;
            use matrix_sdk::ruma::events::StateEventType;
            let raw = room.get_state_event(StateEventType::RoomCreate, "").await?.context("the room's creation event isn't known yet")?;
            let S::Sync(r) = &raw else { bail!("only an invitation's account of the room is known") };
            let v = serde_json::from_str::<Value>(r.json().get())?;
            Kind::from_creation(&v["content"])
        }
    };
    Ok(note(room, said))
}

/// Keeps what a room was made with, and gives the kind to go by
/// ([`settle`]).
fn note(room: &Room, said: Kind) -> Kind {
    let mut k = said;
    if let Ok(r) = ring(&room.client()) {
        let (settled, changed) = settle(&mut r.keys.lock().unwrap(), room.room_id().as_str(), said);
        if settled != said {
            tracing::warn!("the server now shows {} as made without its post-quantum lock or hidden name; not believed", room.room_id());
        }
        k = settled;
        if changed {
            r.persist();
        }
    }
    KINDS.lock().unwrap().insert(mine(room), k);
    k
}

/// Notes how a room was made, as it's created (before its state syncs).
pub fn note_kind(room: &Room, k: Kind) {
    note(room, k);
}

/// A hidden name or topic whose key hadn't arrived when it synced: the
/// SDK drops encrypted state it can't open then and never looks at it
/// again, so the room showed its members' names for good. Read again from
/// the server here and opened with the keys there are now (asking the key
/// backup for missing ones), then put into the room as if synced. Only
/// for rooms with hidden state and no name. Whether anything was opened.
pub async fn repair_hidden_state(room: &Room) -> Result<bool> {
    use matrix_sdk::ruma::api::client::state::get_state_events;
    use matrix_sdk::ruma::events::AnySyncStateEvent;
    if room.state() != matrix_sdk::RoomState::Joined || room.name().is_some() || !known_kind(room).await?.hidden_state {
        return Ok(false);
    }
    {
        // At most once a minute per room: keys arriving in a burst, or a
        // name that really is unset, don't ask the server each time.
        static TRIED: LazyLock<Mutex<HashMap<(OwnedUserId, OwnedRoomId), std::time::Instant>>> = LazyLock::new(Default::default);
        let mut tried = TRIED.lock().unwrap();
        if tried.get(&mine(room)).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(60)) {
            return Ok(false);
        }
        tried.insert(mine(room), std::time::Instant::now());
    }
    let state = room.client().send(get_state_events::v3::Request::new(room.room_id().to_owned())).await?.room_state;
    let mut opened = Vec::new();
    for raw in state {
        let Ok(v) = serde_json::from_str::<Value>(raw.json().get()) else { continue };
        if v["type"] != "m.room.encrypted" || v.get("state_key").is_none() {
            continue;
        }
        let ev = match room.decrypt_event(raw.cast_ref_unchecked::<matrix_sdk::ruma::events::room::encrypted::unstable_state::OriginalSyncStateRoomEncryptedEvent>(), None).await {
            Ok(ev) if ev.encryption_info().is_some() => ev,
            _ => continue,
        };
        let inner: Raw<AnySyncStateEvent> = ev.raw().clone().cast_unchecked();
        let Ok(t) = serde_json::from_str::<Value>(inner.json().get()) else { continue };
        if !["m.room.name", "m.room.topic", "m.room.avatar"].contains(&t["type"].as_str().unwrap_or_default()) {
            continue;
        }
        if let Some(e) = matrix_sdk_base::RawStateEventWithKeys::try_from_raw_state_event(inner) {
            opened.push(e);
        }
    }
    if opened.is_empty() {
        tracing::debug!("{}: its hidden name still can't be opened here", room.room_id());
        return Ok(false);
    }
    let mut changes = matrix_sdk::StateChanges::default();
    room.update_room_info(|mut info| {
        for e in &mut opened {
            info.handle_state_event(e);
        }
        changes.room_infos.insert(room.room_id().to_owned(), info.clone());
        (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::DISPLAY_NAME)
    })
    .await;
    if let Err(e) = room.client().state_store().save_changes(&changes).await {
        tracing::info!("{}: its hidden name was opened, but not kept: {e}", room.room_id());
    }
    tracing::info!("{}: its hidden name and topic were opened after all", room.room_id());
    Ok(true)
}

/// Someone joined a room with a hidden name: those who join only get keys
/// from then on, so the name and topic sent before can't be read by them
/// (they saw a list of names). The room's creator, when it may and knows
/// them, sends them again, once in a while at most. Only the creator, so
/// several members don't all do it.
pub async fn resay_hidden_state(room: &Room) -> Result<()> {
    use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState as S;
    use matrix_sdk::ruma::events::StateEventType;
    if room.state() != matrix_sdk::RoomState::Joined || !known_kind(room).await?.hidden_state {
        return Ok(());
    }
    let Some(S::Sync(create)) = room.get_state_event(StateEventType::RoomCreate, "").await? else { return Ok(()) };
    let creator = serde_json::from_str::<Value>(create.json().get())?["sender"].as_str().unwrap_or_default().to_owned();
    if creator != room.own_user_id().as_str() {
        return Ok(());
    }
    {
        static SAID: LazyLock<Mutex<HashMap<(OwnedUserId, OwnedRoomId), std::time::Instant>>> = LazyLock::new(Default::default);
        let mut said = SAID.lock().unwrap();
        if said.get(&mine(room)).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(300)) {
            return Ok(());
        }
        said.insert(mine(room), std::time::Instant::now());
    }
    if !room.encryption_state().is_state_encrypted() {
        return Ok(());
    }
    if let Some(name) = room.name().filter(|n| !n.is_empty()) {
        room.set_name(name).await?;
    }
    if let Some(topic) = room.topic().filter(|t| !t.is_empty()) {
        room.set_room_topic(&topic).await?;
    }
    tracing::info!("{}: its hidden name and topic were said again for those who joined", room.room_id());
    Ok(())
}

/// [`repair_hidden_state`] for every room of `client` that needs it.
pub async fn repair_all_hidden_state(client: &Client) -> bool {
    let mut any = false;
    for room in client.joined_rooms() {
        if room.name().is_none() {
            match repair_hidden_state(&room).await {
                Ok(done) => any |= done,
                Err(e) => tracing::debug!("{}: couldn't read its hidden name again: {e:#}", room.room_id()),
            }
        }
    }
    any
}

/// Marks a message sent in a room with the lock without it, by choice.
pub const OFF_KEY: &str = "org.whisker.pq.off";

static LOCK_OFF: LazyLock<Mutex<BTreeSet<(OwnedUserId, OwnedRoomId)>>> = LazyLock::new(Default::default);

/// Sends this account's messages in the room without the post-quantum lock (Megolm only),
/// so other apps can read them, until turned back on. For this run only:
/// the lock is always on again after a restart. Reactions, votes and calls
/// stay locked, and so does what your other accounts send there.
pub fn set_lock_off(user: &UserId, room: &RoomId, off: bool) {
    let mut l = LOCK_OFF.lock().unwrap();
    let key = (user.to_owned(), room.to_owned());
    if off {
        l.insert(key);
    } else {
        l.remove(&key);
    }
}

pub fn lock_off(user: &UserId, room: &RoomId) -> bool {
    LOCK_OFF.lock().unwrap().contains(&(user.to_owned(), room.to_owned()))
}

/// Whether this device seals its messages in `room`, made without the lock
/// (the padlock turned on there; off unless chosen, since other apps can't
/// read them). Kept in the vault.
pub fn lock_on(room: &Room) -> bool {
    ring(&room.client()).is_ok_and(|r| r.keys.lock().unwrap().uses_lock(room.room_id().as_str()))
}

/// Turns [`lock_on`] on or off for a room made without the lock.
pub fn set_lock_on(room: &Room, on: bool) -> Result<()> {
    let r = ring(&room.client())?;
    let changed = r.keys.lock().unwrap().set_uses_lock(room.room_id().as_str(), on);
    if changed {
        r.persist();
    }
    Ok(())
}

/// Whether the lock is in use in a room: made with it, sealed in by this
/// device, or someone's key seen there (so this device says its own, and
/// can be handed what they seal).
async fn in_use(room: &Room) -> bool {
    kind(room).await.pq || ring(&room.client()).is_ok_and(|r| r.keys.lock().unwrap().knows(room.room_id().as_str()))
}

/// Sealed messages opened this run, by event id: shown with a small lock.
static SEALED: LazyLock<Mutex<HashSet<OwnedEventId>>> = LazyLock::new(Default::default);

/// Whether this message came sealed with the post-quantum lock (and was
/// opened).
pub fn was_sealed(id: &matrix_sdk::ruma::EventId) -> bool {
    SEALED.lock().unwrap().contains(id)
}

/// The note on a message sent without the lock by choice.
pub fn off_note(raw: &Raw<AnySyncTimelineEvent>) -> Option<crate::timeline::Shield> {
    raw.get_field::<Value>("content").ok().flatten().filter(|c| c[OFF_KEY] == true).map(|_| crate::timeline::Shield { red: false, message: "Sent without the post-quantum lock" })
}

/// Sends an event: sealed with the post-quantum lock in a room that has
/// it, else as it is (Megolm encrypts it in an encrypted room either way).
pub async fn send(room: &Room, event_type: &str, content: Value, txn: Option<&TransactionId>, config: Option<RequestConfig>) -> Result<OwnedEventId> {
    // An encrypted room's kind must be known first: a secure room's event
    // must never go out unsealed because its creation event wasn't read.
    let encrypted = room.latest_encryption_state().await.map(|s| s.is_encrypted()).unwrap_or(true);
    let pq = if encrypted { known_kind(room).await.context("couldn't check how this room was made")?.pq } else { kind(room).await.pq };
    // A room made without the lock, with the padlock turned on: messages
    // (not reactions, votes or calls, which other apps must still read)
    // are sealed too.
    let pq = pq || (encrypted && SHOWN.contains(&event_type) && lock_on(room));
    // The lock turned off for this room's messages (see `set_lock_off`):
    // still Megolm-encrypted, marked so Whisker shows them (with a note)
    // instead of as something a server put in.
    let (pq, content) = if pq && encrypted && lock_off(room.own_user_id(), room.room_id()) && SHOWN.contains(&event_type) {
        let mut content = content;
        content[OFF_KEY] = true.into();
        if let Some(new) = content.get_mut("m.new_content").filter(|n| n.is_object()) {
            new[OFF_KEY] = true.into();
        }
        (false, content)
    } else {
        (pq, content)
    };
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
    if let Ok(r) = ring(&room.client()) {
        r.keys.lock().unwrap().count_sent(room.room_id().as_str(), room.own_user_id().as_str(), &epoch);
        r.persist();
    }
    // Members whose key couldn't be found yet (a device that only just
    // started and hasn't published it) are looked for again shortly.
    tokio::spawn(hand_out_soon(room.clone()));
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

/// Whether Megolm says the event came from `user`. A key from the key
/// backup, a key file or another of this account's devices counts too
/// (Megolm can't tell its device then, but the message still opened with
/// `user`'s session): those were hiding every sealed message on a device
/// that got its keys that way. A session that names someone other than
/// its sender, or one handed over by another member, doesn't.
fn from_user(info: Option<&EncryptionInfo>, user: &str) -> bool {
    let Some(i) = info else { return false };
    i.sender.as_str() == user && i.forwarder.is_none() && !matches!(i.verification_state, VerificationState::Unverified(VerificationLevel::MismatchedSender))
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

/// [`from_device`], or, when Megolm only judged the device on what this
/// device knew then (not signed yet, or not known), the same check against
/// what the server says now: a key or secret often arrives before the news
/// that its device was signed, and was then thrown away for good.
async fn vouched(room: &Room, info: Option<&EncryptionInfo>, user: &str, device: &str) -> bool {
    if from_device(info, user, device) {
        return true;
    }
    let Some(i) = info else { return false };
    let maybe_stale = matches!(i.verification_state, VerificationState::Unverified(VerificationLevel::UnsignedDevice | VerificationLevel::None(_)));
    if !maybe_stale || i.sender.as_str() != user || i.sender_device.as_deref().map(|d| d.as_str()) != Some(device) || i.forwarder.is_some() {
        return false;
    }
    let Ok(uid) = UserId::parse(user) else { return false };
    let enc = room.client().encryption();
    if enc.request_user_identity(&uid).await.is_err() {
        return false;
    }
    let Ok(Some(dev)) = enc.get_device(&uid, device.into()).await else { return false };
    // The Megolm session must really be that device's: its key is the
    // device's Curve25519 key.
    let sender_key = match &i.algorithm_info {
        matrix_sdk::deserialized_responses::AlgorithmInfo::MegolmV1AesSha2 { curve25519_key, .. } => Some(curve25519_key.clone()),
        #[allow(unreachable_patterns)]
        _ => None,
    };
    let key_matches = sender_key.is_some_and(|k| dev.curve25519_key().is_some_and(|c| c.to_base64() == k));
    key_matches && !dev.is_blacklisted() && dev.is_cross_signed_by_owner()
}

/// Keys and secrets being looked at again (by account and event id: your
/// other accounts in the room see the same event, and look again for
/// themselves).
static RETRYING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// A key or secret refused because its device wasn't known as signed (yet):
/// looked at again over the next few minutes, and taken once its device
/// checks out. The news that a device was signed often comes after what it
/// sent, and the event was otherwise thrown away for good.
fn retry_later(room: &Room, raw: &Raw<AnySyncTimelineEvent>, info: Option<&EncryptionInfo>, user: &str, device: &str) {
    let Some(i) = info else { return };
    if !matches!(i.verification_state, VerificationState::Unverified(VerificationLevel::UnsignedDevice | VerificationLevel::None(_))) {
        return;
    }
    let Some(id) = raw.get_field::<String>("event_id").ok().flatten() else { return };
    let id = format!("{}|{id}", room.own_user_id());
    if !RETRYING.lock().unwrap().insert(id.clone()) {
        return;
    }
    let (room, raw, info, user, device) = (room.clone(), raw.clone(), i.clone(), user.to_owned(), device.to_owned());
    tokio::spawn(async move {
        for wait in [3u64, 10, 30, 90, 240] {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            if vouched(&room, Some(&info), &user, &device).await {
                Box::pin(take(&room, &raw, Some(&info))).await;
                break;
            }
        }
        RETRYING.lock().unwrap().remove(&id);
    });
}

/// [`trusted_owner`] for an event's sender, by name.
async fn sender_trusted(room: &Room, sender: &str) -> bool {
    let (Ok(user), Ok(ring)) = (UserId::parse(sender), ring(&room.client())) else { return false };
    trusted_owner(&room.client(), &ring, &user).await
}

/// Whether `user`'s cross-signing identity can be trusted with the room's
/// secrets: verified, or the one first seen (a reset nobody approved, as a
/// server could make, isn't).
async fn trusted_owner(client: &Client, ring: &Ring, user: &UserId) -> bool {
    owner_trust(client, ring, user).await == Some(true)
}

/// [`trusted_owner`], or `None` while their identity isn't known here and
/// couldn't be fetched (offline, say): not a no, only not yet.
async fn owner_trust(client: &Client, ring: &Ring, user: &UserId) -> Option<bool> {
    let enc = client.encryption();
    // Not downloaded yet (someone who just joined): asked for now, rather
    // than taken as untrusted.
    let identity = match enc.get_user_identity(user).await {
        Ok(Some(i)) => Some(i),
        _ => enc.request_user_identity(user).await.ok().flatten(),
    };
    let identity = identity?;
    if identity.has_verification_violation() {
        return Some(false);
    }
    let Some(master) = identity.master_key().get_first_key().map(|k| k.to_base64()) else { return Some(false) };
    let ok = ring.keys.lock().unwrap().pinned(user.as_str(), &master, identity.is_verified());
    if ok {
        ring.persist();
    } else {
        tracing::warn!("{}'s cross-signing identity changed and wasn't verified: their devices don't get secure rooms' secrets", crate::short(&user));
    }
    Some(ok)
}

/// Whether `user` is joined to or invited in `room`. Members come with the
/// sync only as they speak, so someone not known here (after a while
/// offline, say) is looked for in the server's list, not taken as outside.
async fn in_room(room: &Room, user: &UserId) -> bool {
    match room.get_member_no_sync(user).await {
        Ok(Some(m)) => matches!(m.membership(), matrix_sdk::ruma::events::room::member::MembershipState::Join | matrix_sdk::ruma::events::room::member::MembershipState::Invite),
        _ => member_ids(room).await.is_ok_and(|m| m.contains(user)),
    }
}

/// Says this device's key in the room, once (again after someone new
/// turns up, since they can't see what was said before they came).
pub async fn announce(room: &Room) -> Result<()> {
    if !in_use(room).await {
        return Ok(());
    }
    let ring = ring(&room.client())?;
    let room_id = room.room_id().as_str();
    // Said in the room only when the server can't keep it in the profile
    // (where every device finds it without anything sent to the room).
    match published_here(&room.client()).await {
        Some(true) => {
            ring.keys.lock().unwrap().set_announced(room_id, true);
            return Ok(());
        }
        Some(false) => {}
        // Offline: seen to once it's back.
        None => return Ok(()),
    }
    // Marked said before it's sent, under the lock: many events seen at
    // once each start an announcement, and checking first and marking after
    // the send let every one of them through (a room flooded with them).
    let key = {
        let mut k = ring.keys.lock().unwrap();
        if k.announced(room_id) {
            return Ok(());
        }
        k.set_announced(room_id, true);
        k.public_key()
    };
    let device = room.client().device_id().context("not logged in")?.to_string();
    let mut content = json!({ "v": pq::VERSION, "device_id": device, "key": B64.encode(&key) });
    // Vouched for by the account's post-quantum identity too, when this
    // device has it: others who pinned it take the key only then.
    if let Some((user, _)) = me(&room.client()) {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        if let Some(sig) = ring.keys.lock().unwrap().sign_device(&user, &device, &B64.encode(&key), ts) {
            content["ts"] = json!(ts);
            content["pq_signature"] = json!(sig);
        }
    }
    if let Err(e) = send_control(room, pq::DEVICE_TYPE, content, ANNOUNCE_BUDGET).await {
        ring.keys.lock().unwrap().set_announced(room_id, false);
        return Err(e);
    }
    ring.persist();
    Ok(())
}

/// Most post-quantum key announcements one device sends in a room per
/// [`CONTROL_WINDOW`], and most of all its post-quantum housekeeping events
/// there (announcements and handed-out secrets together). Whatever goes
/// wrong, a room never gets more than this from one device.
const ANNOUNCE_BUDGET: usize = 3;
const CONTROL_BUDGET: usize = 20;
const CONTROL_WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Post-quantum housekeeping sent lately, by account, room and kind: when.
/// Each account is a device of its own, with its own budget.
type ControlSent = HashMap<(OwnedUserId, OwnedRoomId, &'static str), Vec<std::time::Instant>>;
static CONTROL_SENT: LazyLock<Mutex<ControlSent>> = LazyLock::new(Default::default);

/// Sends a post-quantum housekeeping event (`kind`: announcement or handed-
/// out secret), unless this device already sent `budget` of that kind, or
/// [`CONTROL_BUDGET`] in all, in the room lately: then it's refused, and
/// what it was for is tried again later (a secret is still owed, a key
/// still unsaid).
async fn send_control(room: &Room, kind: &'static str, content: Value, budget: usize) -> Result<()> {
    {
        let mut sent = CONTROL_SENT.lock().unwrap();
        let now = std::time::Instant::now();
        let (me, room_id) = mine(room);
        let mut total = 0;
        for ((u, r, _), times) in sent.iter_mut() {
            times.retain(|t| now.duration_since(*t) < CONTROL_WINDOW);
            if *r == room_id && *u == me {
                total += times.len();
            }
        }
        let mine = sent.entry((me, room_id, kind)).or_default();
        if mine.len() >= budget || total >= CONTROL_BUDGET {
            tracing::warn!("not sending more post-quantum housekeeping in {} for now ({} lately)", room.room_id(), total);
            bail!("too many post-quantum housekeeping events in this room lately; tried again later");
        }
        mine.push(now);
    }
    room.send_raw(kind, content).with_request_config(crate::timeline::send_config()).await?;
    Ok(())
}

/// This account joined (again) a room: its key is said there again, for
/// those who came while it was away.
pub fn joined(room: &Room) {
    if let Ok(r) = ring(&room.client())
        && r.keys.lock().unwrap().knows(room.room_id().as_str())
    {
        r.keys.lock().unwrap().set_announced(room.room_id().as_str(), false);
        r.persist();
    }
}

/// Hidden housekeeping events of the lock that others sent to each room
/// since it was last read here, and the server's unread count when last
/// looked at. The server can't see inside encrypted events and counts them
/// as unread messages (a badge of 99+ for nothing to read); they're taken
/// off the room's count.
/// By account (its user id) and room: two of your accounts in one room
/// (twins) each have their own count; shared, each reset the other's.
static HIDDEN_UNREAD: LazyLock<Mutex<HashMap<(OwnedUserId, OwnedRoomId), HiddenUnread>>> = LazyLock::new(Default::default);

#[derive(Default)]
struct HiddenUnread {
    /// The server's count when last looked at.
    server: u64,
    /// Hidden events counted in it.
    hidden: u64,
    /// The newest of them, and when it was sent: a read receipt goes there
    /// when it's newer than the newest message, or the server keeps
    /// counting them.
    newest: Option<(OwnedEventId, u64)>,
}

/// A housekeeping event from someone else synced in `room`.
pub fn note_hidden_unread(room: &Room, raw: &Raw<AnySyncTimelineEvent>) {
    let mut all = HIDDEN_UNREAD.lock().unwrap();
    let e = all.entry(hidden_key(room)).or_default();
    e.hidden += 1;
    if let (Ok(Some(id)), Ok(Some(ts))) = (raw.get_field::<OwnedEventId>("event_id"), raw.get_field::<u64>("origin_server_ts"))
        && e.newest.as_ref().is_none_or(|(_, t)| ts >= *t)
    {
        e.newest = Some((id, ts));
    }
}

/// The newest hidden event of the lock synced in `room`, and when it was sent.
pub fn newest_hidden(room: &Room) -> Option<(OwnedEventId, u64)> {
    HIDDEN_UNREAD.lock().unwrap().get(&hidden_key(room)).and_then(|e| e.newest.clone())
}

fn hidden_key(room: &Room) -> (OwnedUserId, OwnedRoomId) {
    (room.own_user_id().to_owned(), room.room_id().to_owned())
}

/// The room's unread count without the lock's hidden events.
pub fn unread(room: &Room) -> u64 {
    let server = room.unread_notification_counts().notification_count;
    let mut all = HIDDEN_UNREAD.lock().unwrap();
    let e = all.entry(hidden_key(room)).or_default();
    // The count went down: read here or on another device.
    if server < e.server || server == 0 {
        e.hidden = 0;
    }
    e.server = server;
    server.saturating_sub(e.hidden)
}

/// Others (`who`) joined `room`: their devices' published keys are fetched
/// again and handed the room's secrets.
pub async fn someone_joined(room: Room, who: Vec<matrix_sdk::ruma::OwnedUserId>) {
    if in_use(&room).await {
        for u in &who {
            forget_published(u);
        }
        hand_out_soon(room).await;
    }
}

/// Published keys are fetched again a few times over the next minutes and
/// the room's secrets handed to any device found: a key, or the signatures
/// on it, is often still on its way when someone joins or is sent to. No
/// event goes to the room unless a device is owed a secret. One run per
/// room at a time.
async fn hand_out_soon(room: Room) {
    static RUNNING: LazyLock<Mutex<HashSet<(OwnedUserId, OwnedRoomId)>>> = LazyLock::new(Default::default);
    if !RUNNING.lock().unwrap().insert(mine(&room)) {
        return;
    }
    for wait in [3u64, 10, 30, 90] {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        if let Err(e) = catch_up(&room).await {
            tracing::info!("couldn't hand post-quantum room secrets to devices found since: {e:#}");
        }
    }
    RUNNING.lock().unwrap().remove(&mine(&room));
}

/// This account left a room (or was removed): what's kept for it goes.
pub fn left(client: &Client, room: &RoomId) {
    if let Some(user) = client.user_id() {
        let key = (user.to_owned(), room.to_owned());
        KINDS.lock().unwrap().remove(&key);
        LOCK_OFF.lock().unwrap().remove(&key);
        MEMBERS_ASKED.lock().unwrap().remove(&key);
    }
    if let Ok(r) = ring(client)
        && r.keys.lock().unwrap().forget_room(room.as_str())
    {
        r.persist();
        tracing::info!("forgot a secure room's keys on leaving it");
    }
}

/// The devices that should be able to read what's sent now, as
/// `user|device#fingerprint`: members' (joined and invited) devices with a
/// known key, each cross-signed by an owner identity that can be trusted.
/// Not this device.
async fn readers(room: &Room, ring: &Ring) -> Result<BTreeSet<String>> {
    // Devices that published their key count even if they never said it here.
    learn_published(room, ring).await;
    let client = room.client();
    let enc = client.encryption();
    let (me_user, me_device) = me(&client).context("not logged in")?;
    let known = ring.keys.lock().unwrap().keys(room.room_id().as_str());
    let mut out = BTreeSet::new();
    for member in member_ids(room).await? {
        let user: &UserId = member.as_ref();
        let theirs: Vec<(&String, &Vec<u8>)> = known.iter().filter(|(n, _)| n.split_once('|').is_some_and(|(u, d)| u == user.as_str() && !(u == me_user && d == me_device))).collect();
        if theirs.is_empty() || !trusted_owner(&client, ring, user).await {
            continue;
        }
        let mut devices = enc.get_user_devices(user).await?;
        // A device not known as signed yet may only be news to this one:
        // asked of the server again, once, before it's left out.
        let stale = theirs.iter().any(|(n, _)| {
            let d = n.split_once('|').map_or("", |(_, d)| d);
            devices.get(&matrix_sdk::ruma::OwnedDeviceId::from(d)).is_none_or(|dev| !dev.is_cross_signed_by_owner())
        });
        if stale && enc.request_user_identity(user).await.is_ok() {
            devices = enc.get_user_devices(user).await?;
        }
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
/// Keeps this device's copy among `copies` of `sender`'s `epoch` in `room`.
fn keep_copy(room: &Room, ring: &Ring, sender: &str, epoch: &str, copies: &Value) {
    let room_id = room.room_id().as_str();
    let Some((my_user, my_device)) = me(&room.client()) else { return };
    let Ok(copies) = serde_json::from_value::<Vec<pq::Copy>>(copies.clone()) else { return };
    let Some(copy) = copies.iter().find(|c| c.user == my_user && c.device == my_device) else { return };
    let Ok(key) = ring.keys.lock().unwrap().device_key() else { return };
    match pq::unwrap(&key, room_id, epoch, sender, copy) {
        Ok(secret) => {
            let new = ring.keys.lock().unwrap().keep(room_id, sender, epoch, secret, now());
            if new {
                ring.persist();
                // Here now: if it's ever lost again, it's asked for anew.
                ASKED.lock().unwrap().remove(&(pq::device_name(&my_user, &my_device), room.room_id().to_owned(), sender.to_owned(), epoch.to_owned()));
                (ring.unlocked)(room.room_id());
            }
        }
        Err(e) => tracing::warn!("a room secret from {} in {} didn't open: {e:#}", crate::short(&sender), crate::short(&room_id)),
    }
}

/// A room secret handed to this device in a to-device message. Olm says
/// which device sent it; that device must be its owner's (cross-signed,
/// its Curve25519 key the one Olm used), the owner's identity the one
/// trusted, and the owner in the room (joined or invited). A device not
/// known as signed yet is checked again over a few minutes: a to-device
/// message comes once.
pub async fn take_to_device(client: &Client, raw: &Raw<matrix_sdk::ruma::events::AnyToDeviceEvent>, info: Option<&EncryptionInfo>) {
    let Ok(v) = serde_json::from_str::<Value>(raw.json().get()) else { return };
    if v["type"].as_str() == Some(pq::REQUEST_TYPE) {
        answer(client, &v, info).await;
        return;
    }
    if let Some(t @ (pq::KEY_REQUEST_TYPE | pq::KEY_OFFER_TYPE)) = v["type"].as_str() {
        take_key(client, &v, info, t == pq::KEY_REQUEST_TYPE).await;
        return;
    }
    if v["type"].as_str() == Some(IDENTITY_SECRET) {
        take_identity(client, &v, info).await;
        return;
    }
    if v["type"].as_str() != Some(pq::KEYS_TYPE) {
        return;
    }
    let Some(info) = info.cloned() else {
        tracing::warn!("a post-quantum room secret came unencrypted; not used");
        return;
    };
    let content = &v["content"];
    let (Some(sender), Some(from_device), Some(epoch), Some(room_id)) = (v["sender"].as_str(), content["sender_device"].as_str(), content["epoch"].as_str(), content["room_id"].as_str()) else { return };
    let Ok(room_id) = RoomId::parse(room_id) else { return };
    let Some(room) = client.get_room(&room_id) else { return };
    let (sender, from_device, epoch, copies) = (sender.to_owned(), from_device.to_owned(), epoch.to_owned(), content["to"].clone());
    let task = async move {
        for wait in [0u64, 3, 10, 30, 90, 240] {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            match olm_vouched(&room.client(), &info, &sender, &from_device).await {
                Some(true) => {}
                Some(false) => continue,
                None => return,
            }
            let (Ok(uid), Ok(ring)) = (UserId::parse(&sender), ring(&room.client())) else { return };
            match owner_trust(&room.client(), &ring, &uid).await {
                Some(true) => {}
                Some(false) => {
                    tracing::warn!("a room secret from {}, whose identity changed unverified; not used", crate::short(&sender));
                    return;
                }
                None => continue,
            }
            if !in_room(&room, &uid).await {
                tracing::info!("a room secret from {}, not known to be in that room; looked at again shortly", crate::short(&sender));
                continue;
            }
            keep_copy(&room, &ring, &sender, &epoch, &copies);
            return;
        }
        tracing::info!("a room secret from {}'s {from_device}, never known as signed by them or in the room; not used", crate::short(&sender));
    };
    tokio::spawn(task);
}

/// Forgets what `owner` handed this device in `room`, as if it had never
/// arrived (for tests).
#[doc(hidden)]
pub fn lose_secrets_from(client: &Client, room: &RoomId, owner: &str) {
    if let Ok(r) = ring(client) {
        r.keys.lock().unwrap().forget_epochs_of(room.as_str(), owner);
    }
}

/// A room secret this device is missing: whose device to ask, and when.
struct Wanted {
    device: Option<String>,
    due: std::time::Instant,
    /// Times asked, and tries in a row that didn't get out.
    asked: u32,
    failed: u32,
}

impl Wanted {
    /// Notes a try, and when the next is due. An ask waits with the server
    /// until its maker is back, so those get rarer (10 minutes, doubling to
    /// 6 hours); one that never left is tried again sooner.
    fn tried(&mut self, went: bool, now: std::time::Instant) {
        let secs = if went {
            self.failed = 0;
            self.asked += 1;
            600u64 << (self.asked - 1).min(6)
        } else {
            self.failed += 1;
            30u64 << (self.failed - 1).min(7)
        };
        self.due = now + std::time::Duration::from_secs(secs.min(if went { 6 * 3600 } else { 3600 }));
    }
}

/// Secrets missing, by device (each has its own), room, maker and epoch:
/// asked for until they come ([`keep_asking`]). One ask wasn't enough: made while offline, or
/// lost, nothing asked again until the message was next read.
static ASKED: LazyLock<Mutex<HashMap<(String, OwnedRoomId, String, String), Wanted>>> = LazyLock::new(Default::default);
/// Something in [`ASKED`] is new or due sooner.
static ASKING: LazyLock<tokio::sync::watch::Sender<()>> = LazyLock::new(|| tokio::sync::watch::channel(()).0);
/// Most secrets one account asks for at a time.
const MAX_WANTED: usize = 256;

/// A client's device, as [`ASKED`] names it.
fn whose(client: &Client) -> Option<String> {
    me(client).map(|(user, device)| pq::device_name(&user, &device))
}

/// A sealed message from `sender` (their `device`, as Megolm says) waits
/// for `epoch`: if it's still missing a little later (it may be on its
/// way), its maker is asked for a copy, and again until it comes. A copy
/// can go missing for good: a device that was locked away or offline, a
/// to-device message lost.
fn ask_for(room: &Room, sender: &str, device: Option<String>, epoch: &str) {
    let Some(me) = whose(&room.client()) else { return };
    let job = (me.clone(), room.room_id().to_owned(), sender.to_owned(), epoch.to_owned());
    {
        let mut asked = ASKED.lock().unwrap();
        if asked.contains_key(&job) {
            return;
        }
        if asked.keys().filter(|k| k.0 == me).count() >= MAX_WANTED {
            // The one tried most in vain makes way (not one tried only a few
            // times: its message, read again, would have it asked anew).
            let Some(old) = asked.iter().filter(|(k, w)| k.0 == me && w.asked + w.failed >= 4).max_by_key(|(_, w)| w.asked + w.failed).map(|(k, _)| k.clone()) else { return };
            asked.remove(&old);
        }
        asked.insert(job, Wanted { device, due: std::time::Instant::now() + std::time::Duration::from_secs(15), asked: 0, failed: 0 });
    }
    ASKING.send_replace(());
}

/// Asks for this account's missing secrets as they fall due, for as long as
/// it's syncing.
pub async fn keep_asking(client: Client) {
    let Some(me) = whose(&client) else { return };
    let mut news = ASKING.subscribe();
    loop {
        let next = ASKED.lock().unwrap().iter().filter(|(k, _)| k.0 == me).map(|(_, w)| w.due).min();
        let wait = async {
            match next {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = news.changed() => continue,
            () = wait => {}
        }
        let now = std::time::Instant::now();
        let due: Vec<_> = ASKED.lock().unwrap().iter().filter(|(k, w)| k.0 == me && w.due <= now).map(|(k, w)| (k.clone(), w.device.clone())).collect();
        for (job, device) in due {
            let (_, room_id, sender, epoch) = &job;
            let missing = ring(&client).is_ok_and(|r| r.keys.lock().unwrap().epoch(room_id.as_str(), sender, epoch).is_none());
            let Some(room) = client.get_room(room_id).filter(|r| missing && r.state() == matrix_sdk::RoomState::Joined) else {
                ASKED.lock().unwrap().remove(&job);
                continue;
            };
            let r = ask(&room, sender, device.as_deref(), epoch).await;
            if let Err(e) = &r {
                tracing::info!("couldn't ask {} for a post-quantum room secret: {e:#}", crate::short(sender));
            }
            if let Some(w) = ASKED.lock().unwrap().get_mut(&job) {
                w.tried(r.is_ok(), std::time::Instant::now());
            }
        }
    }
}

/// This account syncs again: asks that didn't get out go now.
pub fn ask_now(client: &Client) {
    let Some(me) = whose(client) else { return };
    let now = std::time::Instant::now();
    for (_, w) in ASKED.lock().unwrap().iter_mut().filter(|(k, w)| k.0 == me && w.failed > 0) {
        w.due = now;
    }
    ASKING.send_replace(());
}

/// This account syncs again after being offline a while (or starting):
/// this device's key is published if it wasn't, keys that couldn't be
/// looked up are looked up afresh, and what it owes others is handed out.
pub async fn back_online(client: Client) {
    // The sync that just came back is still being read.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    PUBLISHED.lock().unwrap().retain(|_, (_, keys, _)| !keys.is_empty());
    let _ = published_here(&client).await;
    catch_up_all(&client).await;
}

async fn ask(room: &Room, sender: &str, device: Option<&str>, epoch: &str) -> Result<()> {
    let client = room.client();
    let enc = client.encryption();
    let uid = UserId::parse(sender)?;
    let my_device = client.device_id().context("not logged in")?.to_string();
    // The device that sent the message made its secret; any of the
    // sender's devices when Megolm can't say which.
    let pick = |devices: matrix_sdk::encryption::identities::UserDevices| -> Vec<matrix_sdk::encryption::identities::Device> {
        devices
            .devices()
            .filter(|d| device.is_none_or(|id| d.device_id().as_str() == id) && !d.is_blacklisted() && !(Some(d.user_id()) == client.user_id() && d.device_id().as_str() == my_device))
            .collect()
    };
    let mut targets = pick(enc.get_user_devices(&uid).await?);
    if targets.is_empty() {
        // Their devices may not be known here yet.
        enc.request_user_identity(&uid).await?;
        targets = pick(enc.get_user_devices(&uid).await?);
    }
    if targets.is_empty() {
        bail!("the device that made it isn't known");
    }
    let mut content = json!({ "v": pq::VERSION, "room_id": room.room_id(), "epoch": epoch, "requesting_device": my_device });
    // This device's key, signed as when published: the sender may never
    // have got it (their server couldn't fetch it from the profile, and it
    // isn't said in rooms once published), and then left this device out
    // of every secret. With it they can answer, and include it from then on.
    if let Ok(ring) = ring(&client) {
        let key = ring.keys.lock().unwrap().public_key();
        if let Ok(entry) = own_entry(&client, &key).await {
            content["published"] = entry;
            if let Some(id) = ring.keys.lock().unwrap().identity_public() {
                content["identity"] = json!(id);
            }
        }
    }
    let raw = Raw::new(&content)?.cast_unchecked();
    enc.encrypt_and_send_raw_to_device(targets.iter().collect(), pq::REQUEST_TYPE, raw, matrix_sdk_base::crypto::CollectStrategy::AllDevices).await?;
    tracing::info!("asked {} for a post-quantum room secret this device never got", crate::short(&sender));
    Ok(())
}

/// Copies sent again on request lately (`room|user|device|epoch`).
static ANSWERED: LazyLock<Mutex<HashMap<String, std::time::Instant>>> = LazyLock::new(Default::default);

/// Someone asked this device for a copy of one of its room secrets: it's
/// sent again to the asking device if that device could have had it (it
/// was made for that device's key, or while its owner was in the room) and
/// passes the same checks as any reader: the owner in the room now and
/// trusted, the device cross-signed by them and its key the one first
/// seen. Olm must say the request came from that device. Once every 5
/// minutes for the same copy.
async fn answer(client: &Client, v: &Value, info: Option<&EncryptionInfo>) {
    let Some(info) = info else { return };
    let content = &v["content"];
    let (Some(user), Some(device), Some(epoch), Some(room_id)) = (v["sender"].as_str(), content["requesting_device"].as_str(), content["epoch"].as_str(), content["room_id"].as_str()) else { return };
    let Ok(room_id) = RoomId::parse(room_id) else { return };
    let Some(room) = client.get_room(&room_id) else { return };
    let job = format!("{}|{room_id}|{user}|{device}|{epoch}", room.own_user_id());
    {
        let mut answered = ANSWERED.lock().unwrap();
        answered.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(300));
        if answered.len() >= 1024 || answered.contains_key(&job) {
            return;
        }
        answered.insert(job.clone(), std::time::Instant::now());
    }
    let me = room.own_user_id().to_string();
    // Not one of this device's secrets: nothing to do (no event is sent).
    if !ring(client).is_ok_and(|r| r.keys.lock().unwrap().has_own(room_id.as_str(), &me, epoch)) {
        return;
    }
    let (info, user, device, epoch, content) = (info.clone(), user.to_owned(), device.to_owned(), epoch.to_owned(), content.clone());
    // The request comes once: the asker's device or identity may only be
    // news to this one (both were away), so it's looked at again a few times.
    tokio::spawn(async move {
        for wait in [0u64, 5, 20, 60, 180] {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            match olm_vouched(&room.client(), &info, &user, &device).await {
                Some(true) => {}
                Some(false) => continue,
                None => {
                    tracing::info!("a request for a post-quantum room secret not from the device it names; ignored");
                    return;
                }
            }
            // Looked up each time: locked meanwhile, its keys are gone.
            let Ok(ring) = ring(&room.client()) else { return };
            match send_again(&room, &ring, &user, &device, &epoch, &content).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => tracing::info!("couldn't send a post-quantum room secret again: {e:#}"),
            }
        }
        // Not answered after all: the next request is looked at.
        ANSWERED.lock().unwrap().remove(&job);
    });
}

/// Whether that settles it: sent, or refused for good. Else it's worth
/// another try once more is known of the asker.
async fn send_again(room: &Room, ring: &Ring, user: &str, device: &str, epoch: &str, request: &Value) -> Result<bool> {
    let client = room.client();
    let room_id = room.room_id().as_str();
    let me = room.own_user_id().to_string();
    let uid = UserId::parse(user)?;
    if !in_room(room, &uid).await {
        return Ok(false);
    }
    match owner_trust(&client, ring, &uid).await {
        Some(true) => {}
        Some(false) => return Ok(true),
        None => return Ok(false),
    }
    // Its key may be new to this device (published since).
    if ring.keys.lock().unwrap().keys(room_id).get(&pq::device_name(user, device)).is_none() {
        forget_published(&uid);
        learn_published(room, ring).await;
    }
    // Still unknown: the key the request carries, checked as a published one.
    if ring.keys.lock().unwrap().keys(room_id).get(&pq::device_name(user, device)).is_none()
        && let Some(entry) = request.get("published")
    {
        learn_offered(room, ring, &uid, device, entry, request["identity"].as_str()).await;
    }
    let name = pq::device_name(user, device);
    let Some(key) = ring.keys.lock().unwrap().keys(room_id).get(&name).cloned() else { return Ok(false) };
    let Some(dev) = client.encryption().get_device(&uid, device.into()).await? else { return Ok(false) };
    if dev.is_blacklisted() || !dev.is_cross_signed_by_owner() {
        return Ok(false);
    }
    let reader = format!("{name}#{}", pq::fingerprint(&key));
    let Some(secret) = ring.keys.lock().unwrap().again(room_id, &me, user, &reader, epoch) else { return Ok(true) };
    let copy = pq::wrap(room_id, epoch, &me, user, device, &key, &secret)?;
    if !deliver(room, epoch, vec![copy]).await?.is_empty() {
        return Ok(false);
    }
    ring.keys.lock().unwrap().handed(room_id, &me, epoch, &reader);
    ring.persist();
    tracing::info!("sent a post-quantum room secret again to a device that asked for it");
    Ok(true)
}

/// Whether Olm's `info` shows `user`'s `device` sent it, and that device is
/// cross-signed by its owner: Some(false) when it may yet be (its signature
/// still on its way), None when it never will.
async fn olm_vouched(client: &Client, info: &EncryptionInfo, user: &str, device: &str) -> Option<bool> {
    if info.sender.as_str() != user || info.sender_device.as_deref().map(|d| d.as_str()) != Some(device) || info.forwarder.is_some() {
        return None;
    }
    let matrix_sdk::deserialized_responses::AlgorithmInfo::OlmV1Curve25519AesSha2 { curve25519_public_key_base64 } = &info.algorithm_info else { return None };
    let uid = UserId::parse(user).ok()?;
    let enc = client.encryption();
    let dev = enc.get_device(&uid, device.into()).await.ok().flatten();
    let dev = match dev {
        Some(d) if d.is_cross_signed_by_owner() => d,
        _ => {
            let _ = enc.request_user_identity(&uid).await;
            match enc.get_device(&uid, device.into()).await.ok().flatten() {
                Some(d) if d.is_cross_signed_by_owner() => d,
                _ => return Some(false),
            }
        }
    };
    if dev.curve25519_key().is_none_or(|k| &k.to_base64() != curve25519_public_key_base64) || dev.is_blacklisted() {
        return None;
    }
    Some(true)
}

/// Hands copies of a room secret to their devices as Olm-encrypted
/// to-device messages (one per user, holding that user's devices' copies):
/// nothing goes to the room, so nobody's unread count moves and other apps
/// never see them. Devices this one doesn't know are skipped.
async fn deliver(room: &Room, epoch: &str, copies: Vec<pq::Copy>) -> Result<BTreeSet<String>> {
    let client = room.client();
    let enc = client.encryption();
    let my_device = client.device_id().context("not logged in")?.to_string();
    let mut by_user: BTreeMap<String, Vec<pq::Copy>> = BTreeMap::new();
    for c in copies {
        by_user.entry(c.user.clone()).or_default().push(c);
    }
    let mut missed = BTreeSet::new();
    for (user, copies) in by_user {
        let uid = UserId::parse(&user)?;
        let devices = enc.get_user_devices(&uid).await?;
        let targets: Vec<matrix_sdk::encryption::identities::Device> = copies.iter().filter_map(|c| devices.get(&matrix_sdk::ruma::OwnedDeviceId::from(c.device.as_str()))).collect();
        for c in &copies {
            if devices.get(&matrix_sdk::ruma::OwnedDeviceId::from(c.device.as_str())).is_none() {
                missed.insert(pq::device_name(&c.user, &c.device));
            }
        }
        if targets.is_empty() {
            continue;
        }
        let content = json!({ "v": pq::VERSION, "room_id": room.room_id(), "epoch": epoch, "sender_device": my_device, "to": copies });
        let raw = Raw::new(&content)?.cast_unchecked();
        let failed = enc.encrypt_and_send_raw_to_device(targets.iter().collect(), pq::KEYS_TYPE, raw, matrix_sdk_base::crypto::CollectStrategy::AllDevices).await?;
        missed.extend(failed.iter().map(|(u, d)| pq::device_name(u.as_str(), d.as_str())));
    }
    if !missed.is_empty() {
        tracing::info!("{} devices couldn't be sent a post-quantum room secret (no Olm session); tried again later", missed.len());
    }
    Ok(missed)
}

/// Whether `reader` (`user|device#fingerprint`) is among the devices
/// [`deliver`] missed.
fn was_missed(missed: &BTreeSet<String>, reader: &str) -> bool {
    missed.contains(reader.split_once('#').map_or(reader, |(n, _)| n))
}

async fn sending_epoch(room: &Room) -> Result<(String, pq::Secret)> {
    announce(room).await?;
    let ring = ring(&room.client())?;
    let room_id = room.room_id().as_str();
    let me = room.own_user_id().to_string();
    // Those owed earlier secrets get them first: the current one among
    // them, so it can go on being used.
    if let Err(e) = catch_up(room).await {
        tracing::info!("couldn't hand earlier post-quantum room secrets out: {e:#}");
    }
    let readers = readers(room, &ring).await?;
    // New members may be handed the current secret where the room lets them
    // read what came before they joined; elsewhere they get a new one.
    let read_back = matches!(room.history_visibility_or_default(), matrix_sdk::ruma::events::room::history_visibility::HistoryVisibility::Shared | matrix_sdk::ruma::events::room::history_visibility::HistoryVisibility::WorldReadable);
    let current = ring.keys.lock().unwrap().sending(room_id, &me, &readers, now(), read_back);
    if let Some((epoch, secret, new)) = current {
        if !new.is_empty() {
            let known = ring.keys.lock().unwrap().keys(room_id);
            let mut copies = Vec::new();
            for reader in &new {
                let name = reader.split_once('#').map_or(reader.as_str(), |(n, _)| n);
                let (u, d) = name.split_once('|').context("a broken device name")?;
                let key = known.get(name).context("a device's key went missing")?;
                copies.push(pq::wrap(room_id, &epoch, &me, u, d, key, &secret)?);
            }
            let missed = deliver(room, &epoch, copies).await.context("couldn't hand the room secret to new devices")?;
            let mut k = ring.keys.lock().unwrap();
            // Those it didn't reach are handed it on a later try.
            for reader in new.iter().filter(|r| !was_missed(&missed, r)) {
                k.handed(room_id, &me, &epoch, reader);
                if let Some((u, _)) = reader.split_once('|') {
                    k.add_member(room_id, &me, &epoch, u);
                }
            }
            drop(k);
            ring.persist();
        }
        return Ok((epoch, secret));
    }
    if readers.len() > MAX_READERS {
        bail!("this room has too many devices ({}) for the post-quantum padlock (at most {MAX_READERS}). Turn the padlock off here, or use a smaller room", readers.len());
    }
    let known = ring.keys.lock().unwrap().keys(room_id);
    let members: BTreeSet<String> = member_ids(room).await?.iter().map(|m| m.to_string()).collect();
    // The devices members have now: devices made later never get this
    // secret as a late hand-out (see `pq::KeptEpoch::existing`).
    let mut existing = BTreeSet::new();
    let enc = room.client().encryption();
    for m in &members {
        if let Ok(uid) = UserId::parse(m)
            && let Ok(devices) = enc.get_user_devices(&uid).await
        {
            existing.extend(devices.devices().map(|d| pq::device_name(m, d.device_id().as_str())));
        }
    }
    let (epoch, secret) = ring.keys.lock().unwrap().new_epoch(room_id, &me, readers.clone(), members, now());
    ring.keys.lock().unwrap().set_existing(room_id, &me, &epoch, existing);
    ring.persist();
    let mut copies = Vec::new();
    for reader in &readers {
        let name = reader.split_once('#').map_or(reader.as_str(), |(n, _)| n);
        let (u, d) = name.split_once('|').context("a broken device name")?;
        let key = known.get(name).context("a device's key went missing")?;
        copies.push(pq::wrap(room_id, &epoch, &me, u, d, key, &secret)?);
    }
    let missed = deliver(room, &epoch, copies).await.context("couldn't hand out the room secret")?;
    {
        // Those it didn't reach are owed it, and handed it on a later try.
        let mut k = ring.keys.lock().unwrap();
        for reader in readers.iter().filter(|r| was_missed(&missed, r)) {
            k.unhand(room_id, &me, &epoch, reader);
        }
        k.start_sending(room_id, &epoch);
    }
    ring.persist();
    tracing::info!("new post-quantum room secret in {} for {} devices", crate::short(&room_id), readers.len());
    Ok((epoch, secret))
}

/// Devices being handed earlier secrets now (`room|user|device`), so a key
/// seen twice doesn't send them twice.
static HANDING: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Default::default);

/// A device's key turned up: this device's own room secrets made while its
/// owner was in the room are handed to it (an invitee who hadn't joined
/// when the first messages went out, an account that wasn't open, a new
/// device of a member). The same checks as for any reader: a member now,
/// an owner identity that can be trusted, the device cross-signed by it.
pub async fn hand_earlier(room: &Room, user: &str, device: &str) -> Result<usize> {
    let job = format!("{}|{}|{user}|{device}", room.own_user_id(), room.room_id());
    if !HANDING.lock().unwrap().insert(job.clone()) {
        return Ok(0);
    }
    let r = hand_earlier_now(room, user, device).await;
    HANDING.lock().unwrap().remove(&job);
    r
}

/// [`hand_earlier`], tried again a few times while the device can't be
/// vouched for yet: its key often arrives before its owner's signature on
/// it has reached this device, and then it got nothing until this device
/// next sent in the room (another of your own devices waited for keys).
async fn hand_earlier_soon(room: Room, user: String, device: String) {
    for wait in [0u64, 5, 20, 60, 180] {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        match hand_earlier(&room, &user, &device).await {
            Ok(_) if !owed_to(&room, &user, &device) => return,
            Ok(_) => {}
            Err(e) => tracing::info!("couldn't hand earlier post-quantum room secrets to a device: {e:#}"),
        }
    }
}

/// Whether this device still owes `user`'s `device` room secrets.
fn owed_to(room: &Room, user: &str, device: &str) -> bool {
    let Ok(ring) = ring(&room.client()) else { return false };
    let room_id = room.room_id().as_str();
    let me = room.own_user_id().to_string();
    let name = pq::device_name(user, device);
    let k = ring.keys.lock().unwrap();
    let Some(key) = k.keys(room_id).get(&name).cloned() else { return false };
    !k.owed(room_id, &me, user, &format!("{name}#{}", pq::fingerprint(&key))).is_empty()
}

/// This device was verified (or its owner's identity set up): its key is
/// said again in every room using the lock, so the others, which may have
/// passed it over while it wasn't vouched for, hand it what it's owed.
pub async fn announce_again(client: &Client) {
    let Ok(ring) = ring(client) else { return };
    let rooms: Vec<Room> = client.joined_rooms().into_iter().filter(|r| ring.keys.lock().unwrap().knows(r.room_id().as_str())).collect();
    for room in rooms {
        ring.keys.lock().unwrap().set_announced(room.room_id().as_str(), false);
        ring.persist();
        if let Err(e) = announce(&room).await {
            tracing::info!("couldn't announce this device's post-quantum key again: {e:#}");
        }
    }
}

/// Rooms where an event couldn't be decrypted as it synced: when its key
/// comes, [`reread`] looks there too (it may be someone's first key for the
/// lock in a room made without it).
static UNDECRYPTED: LazyLock<Mutex<HashSet<(OwnedUserId, OwnedRoomId)>>> = LazyLock::new(Default::default);

/// An event in `room` couldn't be decrypted as it synced, for this account.
pub fn note_undecryptable(room: &Room) {
    UNDECRYPTED.lock().unwrap().insert(mine(room));
}

/// Room keys came for `room`: its latest keys and secrets are read again.
/// An announced key or a handed-out secret often syncs before the room key
/// that opens it, and the sync doesn't go back to it: the sender then
/// never handed that device its secrets, and the device never read them.
pub async fn reread(room: &Room) {
    let undecrypted = UNDECRYPTED.lock().unwrap().remove(&mine(room));
    if !undecrypted && !in_use(room).await {
        return;
    }
    let mut opts = matrix_sdk::room::MessagesOptions::backward();
    opts.limit = 60u32.into();
    let Ok(page) = room.messages(opts).await else { return };
    for ev in page.chunk.iter().rev() {
        let ty = ev.raw().get_field::<String>("type").ok().flatten();
        if matches!(ty.as_deref(), Some(pq::DEVICE_TYPE | pq::KEYS_TYPE)) {
            take(room, ev.raw(), ev.encryption_info().map(|i| &**i)).await;
        }
    }
}

/// [`hand_earlier`] for every device whose key this device knows in the
/// room: catches up on those that couldn't be handed them when their key
/// turned up (not cross-signed yet, say). Only local work for those that
/// are owed nothing.
pub async fn catch_up(room: &Room) -> Result<usize> {
    if !in_use(room).await {
        return Ok(0);
    }
    let ring = ring(&room.client())?;
    learn_published(room, &ring).await;
    let names: Vec<String> = ring.keys.lock().unwrap().keys(room.room_id().as_str()).into_keys().collect();
    let mut n = 0;
    for name in names {
        let Some((user, device)) = name.split_once('|') else { continue };
        // One that can't be reached doesn't hold up the others.
        match hand_earlier(room, user, device).await {
            Ok(k) => n += k,
            Err(e) => tracing::info!("couldn't hand a device earlier post-quantum room secrets: {e:#}"),
        }
    }
    Ok(n)
}

/// When each device last asked for someone's devices afresh.
static LOOKED: LazyLock<Mutex<HashMap<(String, String), std::time::Instant>>> = LazyLock::new(Default::default);

/// Whether `user`'s devices may be asked for again now: at most once a
/// minute, as some devices are never verified.
fn look_again(client: &Client, user: &str) -> bool {
    let Some(me) = whose(client) else { return false };
    let mut looked = LOOKED.lock().unwrap();
    looked.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(60));
    if looked.contains_key(&(me.clone(), user.to_owned())) {
        return false;
    }
    looked.insert((me, user.to_owned()), std::time::Instant::now());
    true
}

async fn hand_earlier_now(room: &Room, user: &str, device: &str) -> Result<usize> {
    let client = room.client();
    let ring = ring(&client)?;
    let room_id = room.room_id().as_str();
    let me = room.own_user_id().to_string();
    let my_device = client.device_id().context("not logged in")?.to_string();
    if user == me && device == my_device {
        return Ok(0);
    }
    let name = pq::device_name(user, device);
    let Some(key) = ring.keys.lock().unwrap().keys(room_id).get(&name).cloned() else { return Ok(0) };
    let reader = format!("{name}#{}", pq::fingerprint(&key));
    let owed = ring.keys.lock().unwrap().owed(room_id, &me, user, &reader);
    if owed.is_empty() {
        return Ok(0);
    }
    let uid = UserId::parse(user)?;
    if !in_room(room, &uid).await {
        return Ok(0);
    }
    if !trusted_owner(&client, &ring, &uid).await {
        return Ok(0);
    }
    let enc = client.encryption();
    let mut dev = enc.get_device(&uid, device.into()).await?;
    // Verified since, maybe, with no word of it here: the server is asked
    // before the device is passed over.
    if dev.as_ref().is_none_or(|d| !d.is_cross_signed_by_owner()) && look_again(&client, user) && enc.request_user_identity(&uid).await.is_ok() {
        dev = enc.get_device(&uid, device.into()).await?;
    }
    if !dev.is_some_and(|d| !d.is_blacklisted() && d.is_cross_signed_by_owner()) {
        return Ok(0);
    }
    let mut n = 0;
    let _ = my_device;
    for (epoch, secret) in owed {
        let copy = pq::wrap(room_id, &epoch, &me, user, device, &key, &secret)?;
        if !deliver(room, &epoch, vec![copy]).await.context("couldn't hand out an earlier room secret")?.is_empty() {
            continue;
        }
        ring.keys.lock().unwrap().handed(room_id, &me, &epoch, &reader);
        ring.persist();
        n += 1;
    }
    tracing::info!("handed {n} earlier post-quantum room secrets in {} to a device that turned up", crate::short(&room_id));
    Ok(n)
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
    /// From someone whose identity changed and wasn't verified since (a
    /// reset a server could make, with a device of its own): not shown as
    /// theirs.
    Untrusted,
}

/// Body shown for a sealed message that can't be opened yet.
pub const WAITING: &str = "🔒 Waiting for this message's post-quantum key";
/// Body shown for a message that came without the room's lock.
pub const UNSEALED: &str = "⚠ This message came without this room's post-quantum lock (sent from another app, or put in by a server), so it isn't shown.";

/// Body shown for a message from someone whose identity changed unverified.
pub const UNTRUSTED: &str = "⚠ This message's sender's identity changed and hasn't been verified since, so it isn't shown: it may not be them. Verify them to read it.";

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
        // Sent without the lock by choice: shown (with a note) when Megolm
        // says it really is from its sender, so a server can't put one in.
        if SHOWN.contains(&ty) && v["content"][OFF_KEY] == true && from_user(info, v["sender"].as_str().unwrap_or_default()) {
            return match sender_trusted(room, v["sender"].as_str().unwrap_or_default()).await {
                true => Taken::Plain,
                false => Taken::Untrusted,
            };
        }
        return if SHOWN.contains(&ty) {
            Taken::Unsealed
        } else if SEALED_ONLY.contains(&ty) {
            Taken::Used
        } else {
            Taken::Plain
        };
    }
    // (A sealed event doesn't make the room one with the lock: rooms made
    // without it carry sealed messages too, when someone's padlock is on.
    // Only the creation event says so.)
    if let Ok(r) = ring(&room.client()) {
        let news = r.keys.lock().unwrap().mark_seen(room.room_id().as_str());
        if news {
            r.persist();
        }
        // Someone uses the lock here: this device says its key (once), so
        // it can be handed their secrets, whatever becomes of this event.
        if !r.keys.lock().unwrap().announced(room.room_id().as_str()) {
            let room = room.clone();
            tokio::spawn(async move {
                if let Err(e) = announce(&room).await {
                    tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                }
            });
        }
    }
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
            if Some(sender) == room.client().user_id().map(|u| u.as_str()) && Some(device) == room.client().device_id().map(|d| d.as_str()) {
                return Taken::Used;
            }
            if !vouched(room, info, sender, device).await {
                retry_later(room, raw, info, sender, device);
                tracing::debug!("a post-quantum key in {} said to be {}'s {device} isn't vouched for; not used", crate::short(&room_id), crate::short(&sender));
                return Taken::Used;
            }
            if Some(sender) == room.client().user_id().map(|u| u.as_str()) && Some(device) == room.client().device_id().map(|d| d.as_str()) {
                return Taken::Used;
            }
            if !sender_trusted(room, sender).await {
                tracing::warn!("a post-quantum key in {} from {}, whose identity changed unverified; not used", crate::short(&room_id), crate::short(&sender));
                return Taken::Used;
            }
            // Someone whose post-quantum identity is pinned: a key said in a
            // room counts only signed by it (or already known), as a
            // published one.
            let pin = ring.keys.lock().unwrap().identity_pin(sender);
            if let Some(pin) = pin {
                let signed = match (content["pq_signature"].as_str(), content["ts"].as_u64()) {
                    (Some(sig), Some(at)) => pq::device_signed(&pin, sig, sender, device, key, at),
                    _ => false,
                };
                if !pq::device_trusted(true, signed, ring.keys.lock().unwrap().knows_device(&pq::device_name(sender, device), key)) {
                    tracing::info!("a post-quantum key in {} said to be {}'s {device} isn't signed by their post-quantum identity; not used", crate::short(&room_id), crate::short(&sender));
                    return Taken::Used;
                }
            }
            let new = ring.keys.lock().unwrap().learn_key(room_id, sender, device, key, ts);
            match new {
                Ok(_) => {
                    // Not said again for each new key: every device saying
                    // its key once more for every other one it learns of
                    // flooded rooms (hundreds of events). Devices that came
                    // later find this one's key in its profile (published).
                    // A key said again (its device verified since, say) is
                    // handed what it's owed: the first time it may not have
                    // been vouched for yet.
                    let room = room.clone();
                    let (user, device) = (sender.to_owned(), device.to_owned());
                    tokio::spawn(hand_earlier_soon(room, user, device));
                }
                Err(e) => tracing::info!("a post-quantum key from {} not used: {e:#}", crate::short(&sender)),
            }
            Taken::Used
        }
        pq::KEYS_TYPE => {
            let (Some(epoch), Some(from_device_id)) = (content["epoch"].as_str(), content["sender_device"].as_str()) else { return Taken::Used };
            if !vouched(room, info, sender, from_device_id).await {
                retry_later(room, raw, info, sender, from_device_id);
                tracing::debug!("a room secret in {} said to be from {}'s {from_device_id} isn't vouched for; not used", crate::short(&room_id), crate::short(&sender));
                return Taken::Used;
            }
            if !sender_trusted(room, sender).await {
                tracing::warn!("a room secret in {} from {}, whose identity changed unverified; not used", crate::short(&room_id), crate::short(&sender));
                return Taken::Used;
            }
            keep_copy(room, &ring, sender, epoch, &content["to"]);
            Taken::Used
        }
        _ => {
            // Megolm must say who sent it: a server can't put a sealed
            // message in someone else's name, nor a member replay another's.
            if !from_user(info, sender) {
                tracing::warn!("a sealed message in {} said to be from {} doesn't come from them; not shown", crate::short(&room_id), crate::short(&sender));
                return Taken::Unsealed;
            }
            // Megolm's lax check passes a device of a new identity nobody
            // verified (a server can make one): the identity first seen,
            // or one verified since, is required, as for handing secrets out.
            if !sender_trusted(room, sender).await {
                tracing::warn!("a sealed message in {} from {}, whose identity changed unverified; not shown as theirs", crate::short(&room_id), crate::short(&sender));
                return Taken::Untrusted;
            }
            let Ok(sealed) = serde_json::from_value::<pq::Sealed>(content.clone()) else { return Taken::Waiting };
            let Some(secret) = ring.keys.lock().unwrap().epoch(room_id, sender, &sealed.epoch) else {
                ask_for(room, sender, info.and_then(|i| i.sender_device.as_deref()).map(|d| d.to_string()), &sealed.epoch);
                return Taken::Waiting;
            };
            let inner = match pq::open(room_id, sender, &secret, &sealed) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("a sealed message from {} in {} didn't open: {e:#}", crate::short(&sender), crate::short(&room_id));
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
                Ok(r) => {
                    if let Some(id) = v["event_id"].as_str().and_then(|i| OwnedEventId::try_from(i).ok()) {
                        SEALED.lock().unwrap().insert(id);
                    }
                    Taken::Opened(r)
                }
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
        Taken::Untrusted => Err(anyhow!("that message's sender's identity changed and hasn't been verified since")),
        Taken::Used => Err(anyhow!("that isn't a message")),
    }
}

/// How many of the room's members' devices can't read it (no Whisker key
/// seen, or not vouched for by their owner).
/// The members' devices this device leaves out of the room's secrets, and
/// why: (user, device, reason). The same checks as [`readers`], said.
pub async fn left_out(room: &Room) -> Result<Vec<(String, String, String)>> {
    let client = room.client();
    let ring = ring(&client)?;
    learn_published(room, &ring).await;
    let enc = client.encryption();
    let (me_user, me_device) = me(&client).context("not logged in")?;
    let known = ring.keys.lock().unwrap().keys(room.room_id().as_str());
    let members = member_ids(room).await?;
    let changed: BTreeSet<String> = {
        let k = ring.keys.lock().unwrap();
        members.iter().filter(|m| k.identity_change(m.as_str()).is_some()).map(|m| m.to_string()).collect()
    };
    let mut out = Vec::new();
    for member in members {
        let user: &UserId = member.as_ref();
        let devices = enc.get_user_devices(user).await?;
        let trusted = trusted_owner(&client, &ring, user).await;
        let identity = enc.get_user_identity(user).await.ok().flatten();
        for dev in devices.devices() {
            let d = dev.device_id().as_str();
            if user.as_str() == me_user && d == me_device {
                continue;
            }
            let name = pq::device_name(user.as_str(), d);
            let reason = if dev.is_blacklisted() {
                "you blocked this device"
            } else if identity.is_none() {
                "they have no cross-signing identity (their app never set up verification)"
            } else if !trusted {
                "their identity changed since you first saw them, and you haven't verified them: verify them to include them"
            } else if !dev.is_cross_signed_by_owner() {
                "they haven't verified this device"
            } else if !known.contains_key(&name) && changed.contains(user.as_str()) {
                "their post-quantum identity changed: compare the new one with them, then accept it under \"Post-quantum identity changed\""
            } else if !known.contains_key(&name) {
                "its post-quantum key hasn't reached you yet: their profile couldn't be read from your server, so their devices were asked for it directly (it comes once one of them is online), or it isn't on Whisker"
            } else {
                continue;
            };
            let label = dev.display_name().map_or_else(|| d.to_owned(), |n| format!("{n} ({d})"));
            out.push((user.to_string(), label, reason.to_owned()));
        }
    }
    Ok(out)
}

/// Members of `room` whose post-quantum identity changed since it was
/// pinned: (user, the pinned one's fingerprint, the new one's, the new one).
/// Their devices under the new one get no secrets until it's accepted
/// ([`accept_identity`]).
pub async fn identity_changes(room: &Room) -> Result<Vec<(String, String, String, String)>> {
    let ring = ring(&room.client())?;
    let mut out = Vec::new();
    for member in member_ids(room).await? {
        if let Some((was, now)) = ring.keys.lock().unwrap().identity_change(member.as_str()) {
            out.push((member.to_string(), pq::identity_fingerprint(&was), pq::identity_fingerprint(&now), now));
        }
    }
    Ok(out)
}

/// This account's person compared `user`'s new post-quantum identity with
/// them and accepts it (`identity` as shown): pinned, and their devices
/// under it trusted again. False if it's no longer the one waiting.
pub fn accept_identity(client: &Client, user: &str, identity: &str) -> Result<bool> {
    let ring = ring(client)?;
    let done = ring.keys.lock().unwrap().accept_identity(user, identity);
    if done {
        ring.persist();
    }
    Ok(done)
}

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

// ---------------------------------------------------------------------------
// Published keys. Besides saying its key in each room (above, kept for apps
// that only do that), each device publishes it once in its owner's profile
// (MSC4133 custom field `org.whisker.pq.devices`), signed with its own Matrix
// device key, the way its Matrix keys are published to the server. A sender
// then knows every device's key, even one that's off or never opened the
// room, and includes it when it makes a room secret. See docs/PQ_PROTOCOL.md.

/// The profile field holding a user's devices' published keys.
pub const PUBLISHED_FIELD: &str = "org.whisker.pq.devices";
/// The algorithm a published key is for.
const PUBLISHED_ALGORITHM: &str = "ML-KEM-1024";
/// How long another user's published keys are trusted to be current.
const PUBLISHED_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Others' published keys, checked: by user, when fetched, and
/// `(device, key, ts)` for each device whose signature held.
/// `(when, entries, misses in a row)`: someone without the field is asked
/// again after 30 seconds, then less and less often (up to 16 minutes), so
/// a big room of people not using Whisker isn't asked about over and over.
type PublishedCache = HashMap<String, (std::time::Instant, Vec<(String, String, u64)>, u32)>;
static PUBLISHED: LazyLock<Mutex<PublishedCache>> = LazyLock::new(Default::default);

/// The JSON a device signs: the entry without `signatures` or `unsigned`, in
/// Matrix's canonical form.
fn signing_json(entry: &Value) -> Result<String> {
    let mut e = entry.clone();
    if let Some(o) = e.as_object_mut() {
        o.remove("signatures");
        o.remove("unsigned");
    }
    let canon: matrix_sdk::ruma::CanonicalJsonValue = serde_json::from_value(e).context("not canonical JSON")?;
    Ok(canon.to_string())
}

/// This device's published entry, signed with its own device key.
async fn own_entry(client: &Client, key: &[u8]) -> Result<Value> {
    let (user, device) = me(client).context("not logged in")?;
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let mut entry = json!({ "v": pq::VERSION, "algorithm": PUBLISHED_ALGORITHM, "user_id": user, "device_id": device, "key": B64.encode(key), "ts": ts });
    let message = signing_json(&entry)?;
    let signatures = {
        let machine = crate::olm_machine(client).await;
        let machine = machine.as_ref().context("encryption isn't set up")?;
        machine.sign(&message).await?
    };
    let all = serde_json::to_value(&signatures)?;
    let key_id = format!("ed25519:{device}");
    let sig = all[&user][&key_id].as_str().context("the device didn't sign")?.to_owned();
    entry["signatures"] = json!({ user.clone(): { key_id: sig } });
    // The account's post-quantum identity vouches for this device too, once
    // this device has it (from secret storage).
    if let Ok(ring) = ring(client)
        && let Some(pq_sig) = ring.keys.lock().unwrap().sign_device(&user, &device, &B64.encode(key), ts)
    {
        entry["unsigned"] = json!({ "pq_signature": pq_sig });
    }
    Ok(entry)
}

/// Publishes this device's key in its owner's profile, unless it's there
/// already, dropping entries for devices the account no longer has. Whether
/// it wrote anything. Devices of one account write the same field: each
/// checks again now and then (see [`keep_published`]), so one overwritten by
/// another's write is put back.
pub async fn publish(client: &Client) -> Result<bool> {
    let ring = ring(client)?;
    let (user, device) = me(client).context("not logged in")?;
    let uid = UserId::parse(&user)?;
    let key = ring.keys.lock().unwrap().public_key();
    let account = client.account();
    let field = matrix_sdk::ruma::api::client::profile::ProfileFieldName::from(PUBLISHED_FIELD);
    let current = match account.fetch_profile_field_of(uid.clone(), field).await {
        Ok(Some(v)) => v.value().into_owned(),
        Ok(None) => json!({}),
        Err(e) if e.as_client_api_error().is_some_and(|e| e.status_code.as_u16() == 404) => json!({}),
        // Not known what's there: writing now would wipe the keys the
        // account's other devices published.
        Err(e) => return Err(e.into()),
    };
    let mut map = current.as_object().cloned().unwrap_or_default();
    let identity = ring.keys.lock().unwrap().identity_public();
    let signed_as_needed = |e: &Value| identity.is_none() || (e["unsigned"]["pq_signature"].is_string() && map.get(IDENTITY_ENTRY).and_then(|i| i["key"].as_str()) == identity.as_deref());
    if map.get(&device).is_some_and(|e| e["key"].as_str() == Some(&B64.encode(&key)) && signed_as_needed(e)) {
        return Ok(false);
    }
    // Others' entries are kept even for devices this one doesn't know yet:
    // dropping them let a device that hadn't heard of a new sibling wipe
    // its published key. Entries of removed devices are harmless (readers
    // use only devices the account still has), and pruned only when the
    // list grows long.
    // (Entries are about 7 kB with the identity's signature, and a profile
    // holds 64 kB: pruned past 8.)
    if map.len() >= 8 {
        let devices = client.encryption().get_user_devices(&uid).await?;
        map.retain(|d, _| d == &device || d == IDENTITY_ENTRY || devices.get(&matrix_sdk::ruma::OwnedDeviceId::from(d.as_str())).is_some());
    }
    map.insert(device, own_entry(client, &key).await?);
    if let Some(id) = identity {
        map.insert(IDENTITY_ENTRY.to_owned(), json!({ "key": id }));
    }
    let value = matrix_sdk::ruma::api::client::profile::ProfileFieldValue::new(PUBLISHED_FIELD, Value::Object(map))?;
    account.set_profile_field(value).await?;
    tracing::info!("published this device's post-quantum key");
    Ok(true)
}

/// This device's key is in its profile on the server (publishing it now if
/// that hasn't been tried in this run): then nothing needs saying in rooms.
static PUBLISHED_HERE: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);

/// `None` when that can't be told now (offline, say).
async fn published_here(client: &Client) -> Option<bool> {
    let (user, device) = me(client)?;
    let who = format!("{user}|{device}");
    if let Some(ok) = PUBLISHED_HERE.lock().unwrap().get(&who) {
        return Some(*ok);
    }
    let ok = match publish(client).await {
        Ok(_) => true,
        Err(e) if !refused(&e) => {
            tracing::info!("couldn't publish this device's post-quantum key now, tried again later: {e:#}");
            return None;
        }
        Err(e) => {
            tracing::info!("this server doesn't keep the post-quantum key in the profile, so it's said in rooms instead: {e:#}");
            false
        }
    };
    PUBLISHED_HERE.lock().unwrap().insert(who, ok);
    Some(ok)
}

/// Whether the server itself said no (it won't keep the field), rather than
/// being out of reach, overloaded or asking to wait.
fn refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<matrix_sdk::Error>().and_then(|e| e.as_client_api_error()).is_some_and(|e| e.status_code.is_client_error() && e.status_code.as_u16() != 429)
}

/// Whether `raw` is the lock's housekeeping (a key said, a secret handed
/// out): shown only with "Show hidden events".
pub fn is_housekeeping(raw: &Raw<AnySyncTimelineEvent>) -> bool {
    raw.get_field::<String>("type").ok().flatten().is_some_and(|t| t == pq::DEVICE_TYPE || t == pq::KEYS_TYPE)
}

/// [`catch_up`] in every room using the lock.
pub async fn catch_up_all(client: &Client) {
    for room in client.joined_rooms() {
        if let Err(e) = catch_up(&room).await {
            tracing::info!("couldn't hand earlier post-quantum room secrets out in {}: {e:#}", room.room_id());
        }
    }
}

/// [`publish`] soon after starting, then every few hours: again soon if it
/// failed, and a minute after writing (another device of the account may
/// have written the field at the same moment, over this one's entry).
pub async fn keep_published(client: Client) {
    let mut wait = 1u64;
    let mut failed = 0u32;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        wait = match publish(&client).await {
            Ok(wrote) => {
                failed = 0;
                if wrote { 60 } else { PUBLISH_EVERY }
            }
            Err(e) => {
                tracing::info!("couldn't publish this device's post-quantum key (the server may not keep custom profile fields): {e:#}");
                failed += 1;
                if refused(&e) { PUBLISH_EVERY } else { (30u64 << failed.min(9)).min(PUBLISH_EVERY) }
            }
        };
    }
}

/// How often the published key is checked, in seconds.
const PUBLISH_EVERY: u64 = 3 * 3600;

/// A user's published keys, each checked: the entry names this user and
/// device, the device signed it with its Matrix device key, and the key is
/// an ML-KEM-1024 one. (Whether the device is cross-signed and its owner
/// trusted is checked where it's used, as for keys said in a room.)
async fn published_of(client: &Client, user: &UserId) -> Vec<(String, String, u64)> {
    let misses = {
        let cache = PUBLISHED.lock().unwrap();
        match cache.get(user.as_str()) {
            Some((at, v, misses)) => {
                let ttl = if v.is_empty() { std::time::Duration::from_secs(30 << (*misses).min(5)) } else { PUBLISHED_TTL };
                if at.elapsed() < ttl {
                    return v.clone();
                }
                *misses
            }
            None => 0,
        }
    };
    // Asked of the user's own server, through ours: one that's slow or
    // gone doesn't hold up sending (it was asked with no time limit).
    let field = matrix_sdk::ruma::api::client::profile::ProfileFieldName::from(PUBLISHED_FIELD);
    let value = match tokio::time::timeout(std::time::Duration::from_secs(5), client.account().fetch_profile_field_of(user.to_owned(), field)).await {
        Ok(Ok(Some(v))) => v.value().into_owned(),
        _ => Value::Null,
    };
    let mut out: Vec<(String, String, u64, Option<String>)> = Vec::new();
    // Devices of someone this device doesn't follow yet (a member of a big
    // room whose list wasn't loaded) aren't known: asked for, rather than
    // their keys left out (and nobody handing them anything).
    let enc = client.encryption();
    let mut devices = enc.get_user_devices(user).await.ok();
    if let Some(map) = value.as_object()
        && devices.as_ref().is_some_and(|d| map.keys().any(|k| d.get(&matrix_sdk::ruma::OwnedDeviceId::from(k.as_str())).is_none()))
        && tokio::time::timeout(std::time::Duration::from_secs(5), enc.request_user_identity(user)).await.is_ok()
    {
        devices = enc.get_user_devices(user).await.ok();
    }
    if let Some(map) = value.as_object()
        && let Some(devices) = devices
    {
        for (device, entry) in map.iter().take(64) {
            out.extend(checked_entry(user, device, entry, &devices));
        }
    }
    let identity = value.get(IDENTITY_ENTRY).and_then(|i| i["key"].as_str()).map(str::to_owned);
    let out = with_identity(client, user, identity, false, out).await;
    let misses = if out.is_empty() { misses.saturating_add(1) } else { 0 };
    PUBLISHED.lock().unwrap().insert(user.to_string(), (std::time::Instant::now(), out.clone(), misses));
    out
}

/// A published entry for `user`'s `device`, if it names them, is for
/// ML-KEM-1024 and is signed by that device's Matrix key: (device, key,
/// ts, the identity's signature if any).
fn checked_entry(user: &UserId, device: &str, entry: &Value, devices: &matrix_sdk::encryption::identities::UserDevices) -> Option<(String, String, u64, Option<String>)> {
    if entry["user_id"].as_str() != Some(user.as_str()) || entry["device_id"].as_str() != Some(device) || entry["algorithm"].as_str() != Some(PUBLISHED_ALGORITHM) {
        return None;
    }
    let (key, ts) = (entry["key"].as_str()?, entry["ts"].as_u64()?);
    let dev = devices.get(&matrix_sdk::ruma::OwnedDeviceId::from(device))?;
    let signing = dev.ed25519_key()?;
    let sig = entry["signatures"][user.as_str()][format!("ed25519:{device}")].as_str()?;
    let sig = matrix_sdk::encryption::vodozemac::Ed25519Signature::from_base64(sig).ok()?;
    let message = signing_json(entry).ok()?;
    if signing.verify(message.as_bytes(), &sig).is_err() {
        tracing::warn!("{}'s post-quantum key for {device} isn't signed by that device; not used", crate::short(&user));
        return None;
    }
    let pq_sig = entry["unsigned"]["pq_signature"].as_str().map(str::to_owned);
    Some((device.to_owned(), key.to_owned(), ts, pq_sig))
}

/// A device's key that came with its own request for a secret (Olm says
/// that device sent it): learned in `room` as a published one would be,
/// with the same checks.
async fn learn_offered(room: &Room, ring: &Ring, user: &UserId, device: &str, entry: &Value, identity: Option<&str>) -> bool {
    let client = room.client();
    let Ok(devices) = client.encryption().get_user_devices(user).await else { return false };
    let Some(checked) = checked_entry(user, device, entry, &devices) else { return false };
    for (d, key, ts) in with_identity(&client, user, identity.map(str::to_owned), true, vec![checked]).await {
        match ring.keys.lock().unwrap().learn_key(room.room_id().as_str(), user.as_str(), &d, &key, ts) {
            Ok(_) => tracing::info!("learned {}'s post-quantum key for {d} from its request", crate::short(&user)),
            Err(e) => tracing::info!("a post-quantum key sent with a request not used: {e:#}"),
        }
    }
    ring.persist();
    ring.keys.lock().unwrap().keys(room.room_id().as_str()).contains_key(&pq::device_name(user.as_str(), device))
}

/// Name of the account's post-quantum identity in secret storage.
const IDENTITY_SECRET: &str = "org.whisker.pq.identity";

/// The recovery key was entered (or made) here: this account's post-quantum
/// identity is taken from secret storage, or made and kept there if it has
/// none (this device's own, if it had one, so a new recovery key keeps the
/// identity), and this device's key is published signed by it.
pub async fn adopt_identity(client: &Client, recovery_key: &str) -> Result<()> {
    let ring = ring(client)?;
    let store = client.encryption().secret_storage().open_secret_store(recovery_key.trim()).await?;
    let stored = store.get_secret(IDENTITY_SECRET).await?;
    let seed = match stored {
        Some(s) => s,
        None => {
            let seed = ring.keys.lock().unwrap().identity().unwrap_or_else(pq::new_identity);
            store.put_secret(IDENTITY_SECRET, &seed).await?;
            tracing::info!("made this account's post-quantum identity");
            seed
        }
    };
    if ring.keys.lock().unwrap().set_identity(&seed)? {
        ring.persist();
    }
    publish(client).await?;
    Ok(())
}

/// A key for this account's own things kept encrypted on the server (see
/// [`pq::Keyring::identity_derived`]), when this device has the account's
/// post-quantum identity.
pub fn account_key(client: &Client, purpose: &str) -> Option<(zeroize::Zeroizing<[u8; 32]>, String)> {
    let (user, _) = me(client)?;
    ring(client).ok()?.keys.lock().unwrap().identity_derived(&user, purpose)
}

/// Another of this account's devices was just verified here (emoji
/// compared by you): it's handed the account's post-quantum identity,
/// wrapped to its published ML-KEM key (checked as any published key is),
/// as an Olm-encrypted to-device message. Tried for a minute or so while
/// its key isn't published yet.
pub async fn share_identity(client: &Client, device: &matrix_sdk::ruma::DeviceId) {
    let Ok(ring) = ring(client) else { return };
    let Some(seed) = ring.keys.lock().unwrap().identity() else { return };
    let Some((user, my_device)) = me(client) else { return };
    let Ok(uid) = UserId::parse(&user) else { return };
    let Some(secret) = B64.decode(seed.trim_end_matches('=')).ok().and_then(|b| pq::Secret::from_bytes(&b)) else { return };
    let enc = client.encryption();
    for wait in [0u64, 5, 15, 30, 60] {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        let _ = enc.request_user_identity(&uid).await;
        let Ok(Some(dev)) = enc.get_device(&uid, device).await else { continue };
        let field = matrix_sdk::ruma::api::client::profile::ProfileFieldName::from(PUBLISHED_FIELD);
        let Ok(Some(v)) = client.account().fetch_profile_field_of(uid.clone(), field).await else { continue };
        let v = v.value().into_owned();
        let entry = &v[device.as_str()];
        if entry["user_id"].as_str() != Some(&user) || entry["device_id"].as_str() != Some(device.as_str()) || entry["algorithm"].as_str() != Some(PUBLISHED_ALGORITHM) {
            continue;
        }
        let Some(key) = entry["key"].as_str().and_then(|k| B64.decode(k.trim_end_matches('=')).ok()) else { continue };
        let signed = (|| {
            let sig = entry["signatures"][&user][format!("ed25519:{device}")].as_str()?;
            let sig = matrix_sdk::encryption::vodozemac::Ed25519Signature::from_base64(sig).ok()?;
            dev.ed25519_key()?.verify(signing_json(entry).ok()?.as_bytes(), &sig).ok()
        })();
        if signed.is_none() || dev.is_blacklisted() {
            return;
        }
        let Ok(copy) = pq::wrap("", IDENTITY_SECRET, &user, &user, device.as_str(), &key, &secret) else { return };
        let content = json!({ "v": pq::VERSION, "sender_device": my_device, "copy": copy });
        let Ok(raw) = Raw::new(&content) else { return };
        match enc.encrypt_and_send_raw_to_device(vec![&dev], IDENTITY_SECRET, raw.cast_unchecked(), matrix_sdk_base::crypto::CollectStrategy::AllDevices).await {
            Ok(missed) if missed.is_empty() => {
                tracing::info!("handed the account's post-quantum identity to a device just verified");
                return;
            }
            _ => continue,
        }
    }
}

/// The account's post-quantum identity, handed over by another of its
/// devices (see [`share_identity`]): taken if Olm says it came from one of
/// this account's cross-signed devices and this device has none yet (one
/// it has isn't replaced this way), then this device's key is published
/// signed by it.
async fn take_identity(client: &Client, v: &Value, info: Option<&EncryptionInfo>) {
    let Some(info) = info else { return };
    let Some((user, _)) = me(client) else { return };
    let (Some(sender), Some(from)) = (v["sender"].as_str(), v["content"]["sender_device"].as_str()) else { return };
    if sender != user || olm_vouched(client, info, sender, from).await != Some(true) {
        return;
    }
    let Ok(ring) = ring(client) else { return };
    if ring.keys.lock().unwrap().identity().is_some() {
        return;
    }
    let Ok(copy) = serde_json::from_value::<pq::Copy>(v["content"]["copy"].clone()) else { return };
    let Ok(key) = ring.keys.lock().unwrap().device_key() else { return };
    let Ok(secret) = pq::unwrap(&key, "", IDENTITY_SECRET, &user, &copy) else { return };
    if ring.keys.lock().unwrap().set_identity(&B64.encode(secret.bytes())).is_ok() {
        ring.persist();
        tracing::info!("took this account's post-quantum identity from another of its devices");
        if let Err(e) = publish(client).await {
            tracing::info!("couldn't publish this device's key signed by the identity: {e:#}");
        }
    }
}

/// Where a published list keeps its account's post-quantum identity (as
/// `{ "key": <base64 ML-DSA-65 key> }`): not a device id, so Whisker before
/// 0.41.82 passes over it.
const IDENTITY_ENTRY: &str = "org.whisker.pq.identity";

/// The entries of `user`'s published list that pass their post-quantum
/// identity: signed by it, or (for a device seen before the identity was)
/// already known. Someone with no identity seen yet: all of them, as
/// before. Their identity is pinned on first sight; a different one later
/// counts only once they're verified, and only when it came `direct` from
/// one of their devices (Olm says so), never from a profile the server
/// keeps.
async fn with_identity(client: &Client, user: &UserId, identity: Option<String>, direct: bool, entries: Vec<(String, String, u64, Option<String>)>) -> Vec<(String, String, u64)> {
    let Ok(ring) = ring(client) else { return entries.into_iter().map(|(d, k, t, _)| (d, k, t)).collect() };
    let mut good_identity = None;
    // Pinned on first sight; a different one is never taken by itself, not
    // even from a person verified in Matrix (that's Ed25519, what this
    // identity guards against), but waits for this account's person to
    // compare and accept it (see `identity_changes`).
    let _ = direct;
    if let Some(id) = identity.filter(|i| i.len() < 4096) {
        let (ok, changed) = ring.keys.lock().unwrap().identity_pinned(user.as_str(), &id);
        if changed {
            ring.persist();
        }
        if ok {
            good_identity = Some(id);
        } else {
            tracing::warn!("{}'s post-quantum identity changed: their devices under the new one aren't trusted with secrets until it's accepted", crate::short(&user));
        }
    }
    let pinned = ring.keys.lock().unwrap().has_identity_pin(user.as_str());
    let mut out = Vec::new();
    for (device, key, ts, sig) in entries {
        let signed = match (&good_identity, &sig) {
            (Some(id), Some(sig)) => pq::device_signed(id, sig, user.as_str(), &device, &key, ts),
            _ => false,
        };
        if pq::device_trusted(pinned, signed, ring.keys.lock().unwrap().knows_device(&pq::device_name(user.as_str(), &device), &key)) {
            out.push((device, key, ts));
        } else {
            tracing::info!("{}'s {device} isn't signed by their post-quantum identity (it needs the recovery key entered there); not used", crate::short(&user));
        }
    }
    out
}

/// The published keys of the room's members (joined and invited) whose
/// identity can be trusted, learned as if said in the room. Whether any was
/// new (earlier secrets may be owed to it then).
async fn learn_published(room: &Room, ring: &Ring) -> bool {
    let client = room.client();
    let Some((me_user, me_device)) = me(&client) else { return false };
    let Ok(members) = member_ids(room).await else { return false };
    let room_id = room.room_id().as_str();
    let mut news = false;
    // Asked 16 at a time: one by one, a public room of hundreds took minutes
    // (the message said "Sending" all that while).
    use futures_util::StreamExt;
    let all: Vec<(matrix_sdk::ruma::OwnedUserId, Vec<(String, String, u64)>)> = futures_util::stream::iter(members)
        .map(|m| {
            let client = client.clone();
            async move {
                let p = published_of(&client, &m).await;
                (m, p)
            }
        })
        .buffer_unordered(16)
        .collect()
        .await;
    let mut unheard = Vec::new();
    for (member, published) in all {
        let user: &UserId = member.as_ref();
        if published.is_empty() {
            let prefix = format!("{user}|");
            if user.as_str() != me_user && !ring.keys.lock().unwrap().keys(room_id).keys().any(|n| n.starts_with(&prefix)) {
                unheard.push(member.clone());
            }
            continue;
        }
        if !trusted_owner(&client, ring, user).await {
            continue;
        }
        for (device, key, ts) in published {
            if user.as_str() == me_user && device == me_device {
                continue;
            }
            match ring.keys.lock().unwrap().learn_key(room_id, user.as_str(), &device, &key, ts) {
                Ok(true) => news = true,
                Ok(false) => {}
                Err(e) => tracing::info!("a published post-quantum key not used: {e:#}"),
            }
        }
    }
    if news {
        ring.persist();
    }
    if !unheard.is_empty() {
        ask_keys(room, unheard);
    }
    news
}

/// Members asked for their keys lately (`room|user`).
static KEYS_ASKED: LazyLock<Mutex<HashMap<String, std::time::Instant>>> = LazyLock::new(Default::default);

/// Asks `users`' devices for their keys, in a to-device message carrying
/// this device's own: nothing of theirs was found in their profile (their
/// server may refuse other servers' profile lookups, as some do for
/// privacy), and without a key they're left out of every secret. At most
/// once every 6 hours for each member of a room, 16 members at a time.
fn ask_keys(room: &Room, users: Vec<matrix_sdk::ruma::OwnedUserId>) {
    let users: Vec<_> = {
        let mut asked = KEYS_ASKED.lock().unwrap();
        asked.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(6 * 3600));
        users
            .into_iter()
            .filter(|u| {
                let job = format!("{}|{}|{u}", room.own_user_id(), room.room_id());
                if asked.len() >= 4096 || asked.contains_key(&job) {
                    return false;
                }
                asked.insert(job, std::time::Instant::now());
                true
            })
            .take(16)
            .collect()
    };
    if users.is_empty() {
        return;
    }
    let room = room.clone();
    tokio::spawn(async move {
        if let Err(e) = send_key_message(&room, &users, None, pq::KEY_REQUEST_TYPE).await {
            tracing::info!("couldn't ask for post-quantum keys their profiles don't give: {e:#}");
            // Never asked, then: not held back for six hours.
            let mut asked = KEYS_ASKED.lock().unwrap();
            for u in &users {
                asked.remove(&format!("{}|{}|{u}", room.own_user_id(), room.room_id()));
            }
        }
    });
}

/// Sends this device's key (signed as when published) to `users`' devices
/// that are cross-signed by them (only `only` of the first, if given).
async fn send_key_message(room: &Room, users: &[matrix_sdk::ruma::OwnedUserId], only: Option<&str>, ty: &str) -> Result<()> {
    let client = room.client();
    let enc = client.encryption();
    let ring = ring(&client)?;
    let my_device = client.device_id().context("not logged in")?.to_string();
    let key = ring.keys.lock().unwrap().public_key();
    let mut content = json!({ "v": pq::VERSION, "room_id": room.room_id(), "device_id": my_device, "published": own_entry(&client, &key).await? });
    if let Some(id) = ring.keys.lock().unwrap().identity_public() {
        content["identity"] = json!(id);
    }
    let mut targets = Vec::new();
    for user in users {
        let devices = enc.get_user_devices(user).await?;
        targets.extend(devices.devices().filter(|d| {
            !d.is_blacklisted() && d.is_cross_signed_by_owner() && only.is_none_or(|o| d.device_id().as_str() == o) && !(Some(d.user_id()) == client.user_id() && d.device_id().as_str() == my_device)
        }));
    }
    if targets.is_empty() {
        return Ok(());
    }
    let raw = Raw::new(&content)?.cast_unchecked();
    enc.encrypt_and_send_raw_to_device(targets.iter().collect(), ty, raw, matrix_sdk_base::crypto::CollectStrategy::AllDevices).await?;
    tracing::info!("sent this device's post-quantum key to {} devices ({ty})", targets.len());
    Ok(())
}

/// Times a device's key was sent back on its request (`room|user|device`).
static KEYS_OFFERED: LazyLock<Mutex<HashMap<String, std::time::Instant>>> = LazyLock::new(Default::default);

/// A device's key sent to this one ([`KEY_REQUEST_TYPE`] or
/// [`KEY_OFFER_TYPE`]): learned for the room if Olm says that device sent
/// it, it's cross-signed by its owner, the owner is trusted and in the
/// room, and the entry checks out as a published one would. Secrets this
/// device owes it then go out; a request is answered with this device's
/// own key (once every 10 minutes).
///
/// It comes once, so a device that can't be vouched for yet is looked at
/// again a few times.
async fn take_key(client: &Client, v: &Value, info: Option<&EncryptionInfo>, request: bool) {
    let Some(info) = info else { return };
    if take_key_now(client, v, info, request).await {
        return;
    }
    let job = format!("{}|key|{}|{}|{}", client.user_id().map_or("", |u| u.as_str()), v["sender"], v["content"]["device_id"], v["content"]["room_id"]);
    {
        let mut retrying = RETRYING.lock().unwrap();
        if retrying.len() >= 1024 || !retrying.insert(job.clone()) {
            return;
        }
    }
    let (client, v, info) = (client.clone(), v.clone(), info.clone());
    tokio::spawn(async move {
        for wait in [5u64, 20, 60, 180] {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            if take_key_now(&client, &v, &info, request).await {
                break;
            }
        }
        RETRYING.lock().unwrap().remove(&job);
    });
}

/// Whether that settles it (used, or never will be).
async fn take_key_now(client: &Client, v: &Value, info: &EncryptionInfo, request: bool) -> bool {
    let content = &v["content"];
    let (Some(user), Some(device), Some(room_id)) = (v["sender"].as_str(), content["device_id"].as_str(), content["room_id"].as_str()) else { return true };
    let (Ok(room_id), Ok(uid)) = (RoomId::parse(room_id), UserId::parse(user)) else { return true };
    let Some(room) = client.get_room(&room_id) else { return true };
    let Ok(ring) = ring(client) else { return true };
    if !in_use(&room).await {
        return true;
    }
    let vouched = olm_vouched(client, info, user, device).await;
    if vouched.is_none() {
        return true;
    }
    let trust = owner_trust(client, &ring, &uid).await;
    if vouched != Some(true) || trust != Some(true) || !in_room(&room, &uid).await {
        tracing::info!("a post-quantum key sent by {}'s {device} not used (not vouched for, or not in the room)", crate::short(&user));
        return trust == Some(false);
    }
    let name = pq::device_name(user, device);
    let had = ring.keys.lock().unwrap().keys(room_id.as_str()).contains_key(&name);
    if !had
        && let Some(entry) = content.get("published")
        && learn_offered(&room, &ring, &uid, device, entry, content["identity"].as_str()).await
    {
        tokio::spawn(hand_earlier_soon(room.clone(), user.to_owned(), device.to_owned()));
    }
    if request {
        let job = format!("{}|{room_id}|{user}|{device}", room.own_user_id());
        {
            let mut offered = KEYS_OFFERED.lock().unwrap();
            offered.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(600));
            if offered.len() >= 1024 || offered.contains_key(&job) {
                return true;
            }
            offered.insert(job.clone(), std::time::Instant::now());
        }
        if let Err(e) = send_key_message(&room, &[uid], Some(device), pq::KEY_OFFER_TYPE).await {
            tracing::info!("couldn't send this device's post-quantum key back: {e:#}");
            KEYS_OFFERED.lock().unwrap().remove(&job);
        }
    }
    true
}

/// Forgets a user's fetched published keys (a device of theirs changed).
pub fn forget_published(user: &UserId) {
    PUBLISHED.lock().unwrap().remove(user.as_str());
}

/// The devices of `user` whose published key checks out (fetched afresh).
pub async fn published_devices(client: &Client, user: &UserId) -> Vec<String> {
    // Afresh, but not more than every 30 seconds: called for every device
    // checked, it asked the server again each time (a 404 each, for anyone
    // without the field).
    let recent = PUBLISHED.lock().unwrap().get(user.as_str()).is_some_and(|(at, _, _)| at.elapsed() < std::time::Duration::from_secs(30));
    if !recent {
        forget_published(user);
    }
    published_of(client, user).await.into_iter().map(|(d, _, _)| d).collect()
}

/// The server's own list of a room's people, as last asked for.
#[derive(Clone)]
struct MembersAsked {
    at: std::time::Instant,
    /// Who this device knew to be in the room then: once that changes
    /// (someone left, was removed or joined), the list is out of date.
    local: BTreeSet<OwnedUserId>,
    /// Joined or invited, says the server.
    here: BTreeSet<OwnedUserId>,
    /// Left, removed or banned, says the server.
    gone: BTreeSet<OwnedUserId>,
}

impl MembersAsked {
    fn fresh(&self, local: &BTreeSet<OwnedUserId>) -> bool {
        self.at.elapsed() < std::time::Duration::from_secs(60) && self.local == *local
    }
}

static MEMBERS_ASKED: LazyLock<Mutex<HashMap<(OwnedUserId, OwnedRoomId), MembersAsked>>> = LazyLock::new(Default::default);

/// This device just removed, banned or invited someone: who's in the room
/// is asked afresh before the next secret is used, not once that syncs.
pub fn members_changed(room: &RoomId) {
    MEMBERS_ASKED.lock().unwrap().retain(|(_, r), _| r != room);
}

/// Who's in the room (joined or invited), as the server says now as well as
/// this device knows: right after a room is made, the invitations haven't
/// synced yet, and its first secret left out everyone invited. Someone the
/// server says has left is out at once, though this device hasn't synced
/// that yet. Asked of the server at most once a minute per room, unless
/// someone came or went.
async fn member_ids(room: &Room) -> Result<BTreeSet<OwnedUserId>> {
    use matrix_sdk::ruma::api::client::membership::get_member_events;
    use matrix_sdk::ruma::events::room::member::MembershipState;
    let mut out: BTreeSet<_> = room.members(RoomMemberships::JOIN | RoomMemberships::INVITE).await?.iter().map(|m| m.user_id().to_owned()).collect();
    let cached = MEMBERS_ASKED.lock().unwrap().get(&mine(room)).filter(|a| a.fresh(&out)).cloned();
    let asked = match cached {
        Some(a) => a,
        None => {
            let req = get_member_events::v3::Request::new(room.room_id().to_owned());
            match room.client().send(req).await {
                Ok(res) => {
                    let mut a = MembersAsked { at: std::time::Instant::now(), local: out.clone(), here: BTreeSet::new(), gone: BTreeSet::new() };
                    for e in res.chunk.iter().filter_map(|e| e.deserialize().ok()) {
                        let Ok(user) = OwnedUserId::try_from(e.state_key().as_str()) else { continue };
                        if matches!(e.membership(), MembershipState::Join | MembershipState::Invite) { a.here.insert(user) } else { a.gone.insert(user) };
                    }
                    MEMBERS_ASKED.lock().unwrap().insert(mine(room), a.clone());
                    a
                }
                Err(e) => {
                    tracing::debug!("couldn't ask the server who's in a room: {e:#}");
                    return Ok(out);
                }
            }
        }
    };
    out.retain(|u| !asked.gone.contains(u));
    out.extend(asked.here);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::events::AnySyncStateEvent;
    use matrix_sdk::ruma::{room_id, user_id};
    use matrix_sdk::test_utils::mocks::MatrixMockServer;
    use matrix_sdk_test::JoinedRoomBuilder;

    fn state(id: &str, kind: &str, key: &str, sender: &str, content: Value) -> Raw<AnySyncStateEvent> {
        Raw::from_json_string(json!({ "type": kind, "state_key": key, "event_id": id, "sender": sender, "origin_server_ts": 1, "content": content }).to_string()).unwrap()
    }

    fn created(id: &str, kind: Option<Kind>) -> Raw<AnySyncStateEvent> {
        let mut content = json!({ "room_version": "11" });
        if let Some(k) = kind {
            content[CREATE_KEY] = k.creation();
        }
        state(id, "m.room.create", "", "@alice:x.org", content)
    }

    fn member(id: &str, user: &str, membership: &str) -> Raw<AnySyncStateEvent> {
        state(id, "m.room.member", user, user, json!({ "membership": membership }))
    }

    /// As after a restart: only what was saved is known.
    fn restart(client: &Client, saved: &Arc<Mutex<String>>) {
        KINDS.lock().unwrap().retain(|(u, _), _| Some(u.as_ref()) != client.user_id());
        let (json, save) = (saved.lock().unwrap().clone(), saved.clone());
        install(client, Some(json.as_str()).filter(|j| !j.is_empty()), move |j| *save.lock().unwrap() = j.to_owned(), |_| ());
    }

    /// A client of its own user: post-quantum keyrings are kept by user,
    /// so tests running side by side don't share one.
    async fn account(mock: &MatrixMockServer, user: &str) -> Client {
        use matrix_sdk::ruma::{device_id, OwnedUserId};
        mock.client_builder().logged_in_with_token("t".into(), OwnedUserId::try_from(user).unwrap(), device_id!("D").to_owned()).build().await
    }

    #[tokio::test]
    async fn a_server_cannot_take_the_lock_away() {
        let mock = MatrixMockServer::new().await;
        let client = account(&mock, "@server:x.org").await;
        let id = room_id!("!made-locked:x.org");
        let made = Kind { pq: true, hidden_state: true };
        let saved = Arc::new(Mutex::new(String::new()));
        restart(&client, &saved);
        let room = mock.sync_room(&client, JoinedRoomBuilder::new(id).add_state_event(created("$1", Some(made)))).await;
        assert_eq!(known_kind(&room).await.unwrap(), made);

        // The server makes up another creation event, without either.
        mock.sync_room(&client, JoinedRoomBuilder::new(id).add_state_event(created("$2", None))).await;
        restart(&client, &saved);
        let raw = room.get_state_event(matrix_sdk::ruma::events::StateEventType::RoomCreate, "").await.unwrap().unwrap();
        let matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Sync(raw) = raw else { panic!("a joined room") };
        assert!(raw.json().get().contains("$2"), "the made-up event isn't what the store gives: this tests nothing");
        assert_eq!(known_kind(&room).await.unwrap(), made);

        // Nor by saying this account left first.
        left(&client, id);
        restart(&client, &saved);
        assert_eq!(known_kind(&room).await.unwrap(), made);
        assert!(seen_pq(&room));
    }

    #[tokio::test]
    async fn a_room_made_without_the_lock_stays_ordinary() {
        let mock = MatrixMockServer::new().await;
        let client = account(&mock, "@room:x.org").await;
        let id = room_id!("!made-plain:x.org");
        restart(&client, &Arc::default());
        let room = mock.sync_room(&client, JoinedRoomBuilder::new(id).add_state_event(created("$1", None))).await;
        // Marked by an old Whisker, wrongly.
        ring(&client).unwrap().keys.lock().unwrap().mark_pq(id.as_str());
        assert_eq!(known_kind(&room).await.unwrap(), Kind::default());
        assert!(!seen_pq(&room));
    }

    #[test]
    fn the_padlock_is_each_accounts_own() {
        let (a, b, room) = (user_id!("@a:x.org"), user_id!("@b:x.org"), room_id!("!padlock:x.org"));
        set_lock_off(a, room, true);
        assert!(lock_off(a, room) && !lock_off(b, room) && !lock_off(a, room_id!("!other:x.org")));
        set_lock_off(b, room, false);
        assert!(lock_off(a, room));
        set_lock_off(a, room, false);
        assert!(!lock_off(a, room));
    }

    /// Two of your accounts in one room each ask for, and look again for,
    /// the secrets they lack: one asking doesn't stop the other. (Each then
    /// had a different person's secrets, and neither had both.)
    #[tokio::test]
    async fn each_account_asks_for_itself() {
        let mock = MatrixMockServer::new().await;
        let (a, b) = (account(&mock, "@one:x.org").await, account(&mock, "@two:x.org").await);
        let id = room_id!("!both:x.org");
        let ra = mock.sync_room(&a, JoinedRoomBuilder::new(id)).await;
        let rb = mock.sync_room(&b, JoinedRoomBuilder::new(id)).await;
        let asked = || ASKED.lock().unwrap().keys().filter(|j| j.1.as_str() == "!both:x.org").count();
        ask_for(&ra, "@carol:x.org", None, "e1");
        ask_for(&rb, "@carol:x.org", None, "e1");
        assert_eq!(asked(), 2, "both accounts ask");
        ask_for(&ra, "@carol:x.org", None, "e1");
        assert_eq!(asked(), 2, "an account doesn't ask twice");
        note_undecryptable(&ra);
        note_undecryptable(&rb);
        assert!(UNDECRYPTED.lock().unwrap().remove(&mine(&ra)));
        assert!(UNDECRYPTED.lock().unwrap().contains(&mine(&rb)), "one account reading again leaves the other's to do");
    }

    /// A missing secret is asked for until it comes, never given up on.
    #[test]
    fn a_missing_secret_is_asked_for_until_it_comes() {
        let now = std::time::Instant::now();
        let mut w = Wanted { device: None, due: now, asked: 0, failed: 0 };
        let mut next = |went| {
            w.tried(went, now);
            (w.due - now).as_secs()
        };
        // Offline: soon again, then a little less often, at least hourly.
        assert_eq!([next(false), next(false), next(false)], [30, 60, 120]);
        assert_eq!((0..50).map(|_| next(false)).max(), Some(3600));
        // Asked: the server holds it for its maker; again if none comes.
        assert_eq!([next(true), next(true), next(true)], [600, 1200, 2400]);
        assert_eq!((0..50).map(|_| next(true)).max(), Some(6 * 3600));
        assert_eq!(next(false), 30);
    }

    /// Back online: what couldn't be asked goes at once, for that account.
    #[tokio::test]
    async fn asks_that_failed_go_once_back_online() {
        let mock = MatrixMockServer::new().await;
        let (a, b) = (account(&mock, "@back:x.org").await, account(&mock, "@away:x.org").await);
        let id = room_id!("!back:x.org");
        for c in [&a, &b] {
            let room = mock.sync_room(c, JoinedRoomBuilder::new(id)).await;
            ask_for(&room, "@carol:x.org", None, "e1");
            ASKED.lock().unwrap().get_mut(&(whose(c).unwrap(), id.to_owned(), "@carol:x.org".into(), "e1".into())).unwrap().tried(false, std::time::Instant::now());
        }
        ask_now(&a);
        let due = |c: &Client| ASKED.lock().unwrap().iter().any(|(k, w)| Some(&k.0) == whose(c).as_ref() && w.due <= std::time::Instant::now());
        assert!(due(&a), "asked again at once");
        assert!(!due(&b), "the other account isn't back yet");
        forget(&a);
        assert!(!ASKED.lock().unwrap().keys().any(|k| Some(&k.0) == whose(&a).as_ref()), "nothing kept of a locked account");
    }

    /// The profile couldn't be read: it isn't taken as empty and written
    /// over, which wiped the account's other devices' published keys.
    #[tokio::test]
    async fn a_failed_look_never_wipes_published_keys() {
        use wiremock::matchers::method;
        let mock = MatrixMockServer::new().await;
        let client = account(&mock, "@publish:x.org").await;
        restart(&client, &Arc::new(Mutex::new(String::new())));
        wiremock::Mock::given(method("GET")).respond_with(wiremock::ResponseTemplate::new(502)).mount(mock.server()).await;
        wiremock::Mock::given(method("PUT")).respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({}))).expect(0).mount(mock.server()).await;
        let e = publish(&client).await.unwrap_err();
        assert!(!refused(&e), "a failing server hasn't refused: {e:#}");
        assert_eq!(published_here(&client).await, None, "not remembered as a server that can't keep it");
    }

    #[tokio::test]
    async fn removed_members_are_out_at_once() {
        let mock = MatrixMockServer::new().await;
        let client = account(&mock, "@members:x.org").await;
        let id = room_id!("!members:x.org");
        let list = Arc::new(Mutex::new(Value::Null));
        let serve = |bob: &str, carol: &str| {
            let one = |user: &str, m: &str| json!({ "type": "m.room.member", "room_id": id, "state_key": user, "sender": user, "event_id": format!("${m}{}", &user[1..4]), "origin_server_ts": 1, "content": { "membership": m } });
            *list.lock().unwrap() = json!({ "chunk": [one("@bob:x.org", bob), one("@carol:x.org", carol)] });
        };
        serve("join", "join");
        let now = list.clone();
        wiremock::Mock::given(wiremock::matchers::path_regex("/members$"))
            .respond_with(move |_: &wiremock::Request| wiremock::ResponseTemplate::new(200).set_body_json(&*now.lock().unwrap()))
            .mount(mock.server())
            .await;
        let (bob, carol) = (user_id!("@bob:x.org"), user_id!("@carol:x.org"));
        let room = mock.sync_room(&client, JoinedRoomBuilder::new(id).add_state_event(member("$b", bob.as_str(), "join")).add_state_event(member("$c", carol.as_str(), "join"))).await;
        let who = member_ids(&room).await.unwrap();
        assert!(who.contains(bob) && who.contains(carol));

        // Bob is removed, and that syncs: well within the minute.
        serve("leave", "join");
        mock.sync_room(&client, JoinedRoomBuilder::new(id).add_state_event(member("$b2", bob.as_str(), "leave"))).await;
        let who = member_ids(&room).await.unwrap();
        assert!(!who.contains(bob) && who.contains(carol));

        // Carol is removed by this device, before that syncs.
        serve("leave", "ban");
        members_changed(id);
        let who = member_ids(&room).await.unwrap();
        assert!(!who.contains(bob) && !who.contains(carol));
    }
}
