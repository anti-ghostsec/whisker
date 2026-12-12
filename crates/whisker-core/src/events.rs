//! One event stream for every logged-in account.

use crate::profile::AccountId;
use crate::timeline::Media;
use matrix_sdk::ruma::{MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedUserId};

#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// An account was added, removed, relabelled, or a vault locked/unlocked.
    AccountsChanged,
    /// An account's server moved and the account now uses its new address
    /// (a new client: anything holding the old one should fetch it again).
    Moved { account: AccountId },
    /// A message arrived in a room one of our accounts is in. `body` is
    /// readable text (images, files and undecryptable messages get a label).
    Message {
        account: AccountId,
        room_id: OwnedRoomId,
        event_id: OwnedEventId,
        sender: OwnedUserId,
        sender_name: Option<String>,
        sender_avatar: Option<OwnedMxcUri>,
        body: String,
        origin_server_ts: MilliSecondsSinceUnixEpoch,
        /// False for undecryptable messages and media labels: the AI ignores those.
        is_text: bool,
        /// An `m.notice`: by Matrix convention bot output, which bots never answer.
        is_notice: bool,
        reply_to: Option<OwnedEventId>,
        media: Option<Box<Media>>,
        /// A reply in a thread: the thread's first message.
        thread: Option<OwnedEventId>,
        /// Mentions of people in `body`: (name as shown, user id).
        pills: Vec<(String, String)>,
        /// A warning about who really sent it (encrypted messages).
        shield: Option<crate::timeline::Shield>,
        /// A poll: `body` is its question.
        poll: Option<Box<crate::polls::Poll>>,
    },
    /// A vote in a poll, or its end.
    Vote { account: AccountId, room_id: OwnedRoomId, vote: crate::polls::Vote },
    /// Something said about a call (an invite, an answer, a hang-up…) in a
    /// room, by `sender` (who may be this account, from another device),
    /// at `ts`: old ones come too, when catching up.
    Call { account: AccountId, room_id: OwnedRoomId, sender: OwnedUserId, said: crate::calls::Said, ts: matrix_sdk::ruma::MilliSecondsSinceUnixEpoch },
    /// Messages in a room may have been missed: we just joined it (what was
    /// said while we were invited, or away, never comes by syncing), or a
    /// sync skipped some (`limited`, after being offline a while). Its
    /// history is to be fetched again rather than trusted as cached.
    Gap { account: AccountId, room_id: OwnedRoomId, joined: bool },
    /// A room event (join, leave, rename, …) as a notice line.
    Notice { account: AccountId, item: Box<crate::timeline::HistoryItem>, room_id: OwnedRoomId },
    /// Someone's read receipt in a room moved.
    Receipts { account: AccountId, room_id: OwnedRoomId },
    /// Keys arrived that may unlock messages shown as undecryptable.
    RoomKeys { account: AccountId, rooms: Vec<OwnedRoomId> },
    /// A message was edited; `body` is its new text. `sender` sent the
    /// edit: only apply it to a message `sender` wrote (anyone can send an
    /// edit pointing at anyone's message).
    Edited { account: AccountId, room_id: OwnedRoomId, target: OwnedEventId, sender: OwnedUserId, body: String },
    /// Someone reacted to a message with an emoji.
    Reaction { account: AccountId, room_id: OwnedRoomId, reaction: crate::timeline::Reaction },
    /// Who is typing in a room changed (never includes ourselves).
    Typing { account: AccountId, room_id: OwnedRoomId, users: Vec<OwnedUserId> },
    /// A message was deleted.
    Redacted { account: AccountId, room_id: OwnedRoomId, target: OwnedEventId },
    /// A verification started, moved on or ended.
    Verification { account: AccountId, user: OwnedUserId, flow_id: String, state: crate::verify::VerifyState },
    /// A sync response arrived: rooms, names or unread counts may have changed.
    Synced { account: AccountId },
    /// These people's identities were first seen or changed (a new login
    /// reset, verified, or broken): marks on their messages may be stale.
    Identities { account: AccountId, users: Vec<OwnedUserId> },
    AccountError {
        account: AccountId,
        message: String,
    },
}
