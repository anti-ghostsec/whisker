//! Unread messages counted here, from what sync brings and the account's
//! own read receipts. The server counts only what notifies, so a room that
//! doesn't (muted, or only for mentions) showed nothing; this counts its
//! messages too. Only what arrived while Whisker ran is counted (nothing
//! is kept between runs).

use matrix_sdk::Room;
use matrix_sdk::ruma::events::receipt::{ReceiptThread, ReceiptType};
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Most messages kept per room ("999+" past that).
const MOST: usize = 1000;

/// Each account's unread messages in each room, oldest first.
/// Forgotten (the last vault was locked).
pub fn forget_all() {
    UNREAD.lock().unwrap().clear();
}

static UNREAD: LazyLock<Mutex<HashMap<(OwnedUserId, OwnedRoomId), Vec<OwnedEventId>>>> = LazyLock::new(Default::default);

/// The little of an event that counting needs, read in one pass (each
/// field was parsed out of the event on its own).
#[derive(serde::Deserialize)]
struct Peek {
    #[serde(rename = "type")]
    ty: String,
    sender: Option<String>,
    event_id: Option<OwnedEventId>,
    #[serde(default)]
    content: PeekContent,
    #[serde(default)]
    unsigned: PeekUnsigned,
}

#[derive(serde::Deserialize, Default)]
struct PeekContent {
    #[serde(rename = "m.relates_to")]
    relates_to: Option<PeekRelation>,
}

#[derive(serde::Deserialize)]
struct PeekRelation {
    rel_type: Option<String>,
}

#[derive(serde::Deserialize, Default)]
struct PeekUnsigned {
    redacted_because: Option<serde::de::IgnoredAny>,
}

impl Peek {
    /// An event of a type that's a message to read: not an edit (in
    /// encrypted rooms that's only known once opened; those count as
    /// messages), not deleted.
    fn is_message(&self) -> bool {
        matches!(self.ty.as_str(), "m.room.message" | "m.sticker" | "m.room.encrypted" | "m.poll.start" | "org.matrix.msc3381.poll.start" | crate::pq::MESSAGE_TYPE)
            && self.content.relates_to.as_ref().and_then(|r| r.rel_type.as_deref()) != Some("m.replace")
            && self.unsigned.redacted_because.is_none()
    }
}

/// What sync brought for `room`: its new messages, and the account's own
/// read receipts (read up to there here or on another device).
pub async fn synced(room: &Room, events: &[matrix_sdk::deserialized_responses::TimelineEvent]) {
    let me = room.own_user_id().to_owned();
    {
        let mut all = UNREAD.lock().unwrap();
        let list = all.entry((me.clone(), room.room_id().to_owned())).or_default();
        for ev in events {
            let Ok(peek) = ev.raw().deserialize_as_unchecked::<Peek>() else { continue };
            if !peek.is_message() {
                continue;
            }
            if peek.sender.as_deref() == Some(me.as_str()) {
                // Writing in a room is reading it.
                list.clear();
                continue;
            }
            if let Some(id) = peek.event_id
                && !list.contains(&id)
            {
                list.push(id);
                if list.len() > MOST {
                    list.remove(0);
                }
            }
        }
        if list.is_empty() {
            return;
        }
    }
    // Read up to the newer of the account's two receipts (public, private).
    let mut read = Vec::new();
    for kind in [ReceiptType::Read, ReceiptType::ReadPrivate] {
        if let Ok(Some((id, _))) = room.load_user_receipt(kind, &ReceiptThread::Unthreaded, &me).await {
            read.push(id);
        }
    }
    let mut all = UNREAD.lock().unwrap();
    let Some(list) = all.get_mut(&(me, room.room_id().to_owned())) else { return };
    if let Some(at) = read.iter().filter_map(|id| list.iter().position(|x| x == id)).max() {
        list.drain(..=at);
    }
}

/// `user`'s unread messages in `room` (0 when none are known).
pub fn count(user: &UserId, room: &RoomId) -> u64 {
    UNREAD.lock().unwrap().get(&(user.to_owned(), room.to_owned())).map_or(0, |l| l.len() as u64)
}

/// `user` read `room` here (marked it read).
pub fn read(user: &UserId, room: &RoomId) {
    UNREAD.lock().unwrap().remove(&(user.to_owned(), room.to_owned()));
}
