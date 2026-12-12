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

/// Whether an event of this type, sent by someone else, is a message to read.
fn is_message(raw: &matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncTimelineEvent>) -> bool {
    let ty = raw.get_field::<String>("type").ok().flatten().unwrap_or_default();
    if !matches!(ty.as_str(), "m.room.message" | "m.sticker" | "m.room.encrypted" | "m.poll.start" | "org.matrix.msc3381.poll.start" | crate::pq::MESSAGE_TYPE) {
        return false;
    }
    // Edits aren't new messages (in encrypted rooms that's only known once
    // opened; those count as messages).
    let rel = raw.get_field::<serde_json::Value>("content").ok().flatten().and_then(|c| c["m.relates_to"]["rel_type"].as_str().map(str::to_owned));
    rel.as_deref() != Some("m.replace") && raw.get_field::<serde_json::Value>("unsigned").ok().flatten().is_none_or(|u| u.get("redacted_because").is_none())
}

/// What sync brought for `room`: its new messages, and the account's own
/// read receipts (read up to there here or on another device).
pub async fn synced(room: &Room, events: &[matrix_sdk::deserialized_responses::TimelineEvent]) {
    let me = room.own_user_id().to_owned();
    {
        let mut all = UNREAD.lock().unwrap();
        let list = all.entry((me.clone(), room.room_id().to_owned())).or_default();
        for ev in events {
            let raw = ev.raw();
            let sender = raw.get_field::<String>("sender").ok().flatten();
            if sender.as_deref() == Some(me.as_str()) {
                // Writing in a room is reading it.
                if is_message(raw) {
                    list.clear();
                }
                continue;
            }
            if !is_message(raw) {
                continue;
            }
            if let Ok(Some(id)) = raw.get_field::<OwnedEventId>("event_id")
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
