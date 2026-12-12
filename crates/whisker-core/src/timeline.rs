//! Room lists, message history, media and sending, in plain types the UI can show.

use anyhow::{Context, Result, anyhow, bail};
use matrix_sdk::media::{MediaFormat, MediaRequestParameters, MediaThumbnailSettings};
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::room::edit::EditedContent;
use matrix_sdk::room::reply::{EnforceThread, Reply};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::events::room::message::{
    AddMentions, MessageType, Relation, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
};
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncStateEvent, AnySyncTimelineEvent, SyncMessageLikeEvent, SyncStateEvent};
use matrix_sdk::ruma::{
    EventId, MilliSecondsSinceUnixEpoch, MxcUri, OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedUserId, RoomId, UInt, UserId,
};
use matrix_sdk::{Client, Room};
use std::collections::HashMap;
use std::path::Path;

/// Shown for messages this device has no keys for yet.
/// Whether a message body is the "can't decrypt" placeholder.
pub fn is_undecryptable(body: &str) -> bool {
    body.starts_with(UNDECRYPTABLE)
}

/// Why a message can't be decrypted, in plain words.
pub fn undecryptable_reason(r: &matrix_sdk::deserialized_responses::UnableToDecryptReason) -> String {
    use matrix_sdk::deserialized_responses::UnableToDecryptReason as R;
    match r {
        R::MissingMegolmSession { withheld_code: None } => "no key for it on this device".into(),
        R::MissingMegolmSession { withheld_code: Some(matrix_sdk::deserialized_responses::WithheldCode::Unverified) } => {
            "sent while this device wasn't verified: verify it (with the recovery key or another device) and it's read".into()
        }
        R::MissingMegolmSession { withheld_code: Some(code) } => format!("the sender's device withheld the key: {code}"),
        R::UnknownMegolmMessageIndex => "this device has the key, but only from a later message on".into(),
        R::MegolmDecryptionFailure => "the key on this device doesn't fit it".into(),
        R::MismatchedIdentityKeys => "the key came from a device that doesn't match the sender".into(),
        R::SenderIdentityNotTrusted(_) => "the sender isn't trusted enough".into(),
        R::MalformedEncryptedEvent => "the message is malformed".into(),
        other => format!("{other:?}"),
    }
}

pub const UNDECRYPTABLE: &str = "Encrypted message — this device doesn't have the key yet";

#[derive(Debug, Clone)]
pub struct RoomSummary {
    pub room_id: OwnedRoomId,
    pub name: String,
    pub invite: bool,
    pub avatar: Option<OwnedMxcUri>,
    pub topic: Option<String>,
    pub encrypted: bool,
    pub unread: u64,
    /// Unread messages, counted here: also in rooms that don't notify
    /// (where `unread` stays 0).
    pub unread_messages: u64,
    pub members: u64,
    pub latest: Option<HistoryItem>,
    /// Favourite ("pinned") rooms sort first. Stored as the standard
    /// `m.favourite` tag, so other clients see it too.
    pub pinned: bool,
    /// A direct chat with someone (listed under People).
    pub direct: bool,
    /// A space: a folder of rooms rather than a chat.
    pub is_space: bool,
    /// For spaces: the rooms (and spaces) it lists, in its order.
    pub children: Vec<OwnedRoomId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    File,
}

/// An attachment on a message.
#[derive(Debug, Clone)]
pub struct Media {
    pub kind: MediaKind,
    pub source: MediaSource,
    /// A server-made thumbnail, when the sender provided one.
    pub thumbnail: Option<MediaSource>,
    pub name: String,
    pub mime: Option<String>,
    pub size: Option<u64>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    /// Not sent as a file but as a text message of its link: what it is
    /// isn't known until the server is asked (`files::probe`).
    pub linked: bool,
    /// How long a video or sound file runs, as its message says.
    pub duration: Option<std::time::Duration>,
}

#[derive(Debug, Clone)]
pub struct HistoryItem {
    pub event_id: OwnedEventId,
    pub sender: OwnedUserId,
    pub sender_name: Option<String>,
    pub sender_avatar: Option<OwnedMxcUri>,
    pub body: String,
    pub ts: MilliSecondsSinceUnixEpoch,
    pub reply_to: Option<OwnedEventId>,
    pub media: Option<Media>,
    pub edited: bool,
    /// A room event (join, rename, …) described in `body`, not a message.
    pub notice: bool,
    /// For join/leave notices: whose membership changed and how.
    pub member: Option<MemberChange>,
    /// A reply in a thread: the message that started it.
    pub thread: Option<OwnedEventId>,
    /// Mentions of people in the text: (name as shown, user id), and custom
    /// emoji in it: (`:name:` as in the text, `mxc://` address of its picture).
    pub pills: Vec<(String, String)>,
    /// A warning about who really sent an encrypted message.
    pub shield: Option<Shield>,
    /// Room events: what exactly changed, one line per value (shown in
    /// developer mode; see `notices::changes`).
    pub details: Vec<String>,
    /// A room event with no sentence of its own ("… sent m.room.x"), shown
    /// in developer mode, or a hidden event (see `hidden_item` and
    /// [`HistoryItem::is_hidden_event`]), shown only with "Show hidden events".
    pub dev_only: bool,
    /// A poll: `body` is its question.
    pub poll: Option<Box<crate::polls::Poll>>,
    /// An `m.notice`: by Matrix convention a bot's or a server's words,
    /// shown quieter than people's.
    pub bot: bool,
}

/// Whether an event is an `m.notice` message.
pub fn is_bot_notice(raw: &matrix_sdk::ruma::serde::Raw<AnySyncTimelineEvent>) -> bool {
    raw.get_field::<serde_json::Value>("content").ok().flatten().is_some_and(|c| c["msgtype"] == "m.notice")
}

/// Element's warning shield on an encrypted message, in its lax mode: no
/// nagging about people you never verified, but a word when the sending
/// device isn't verified by its owner, is unknown, or the person's
/// identity changed since you verified them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shield {
    /// Red (the identity changed, or the sender doesn't match) or grey.
    pub red: bool,
    pub message: &'static str,
}

pub fn shield(info: Option<&matrix_sdk::deserialized_responses::EncryptionInfo>) -> Option<Shield> {
    use matrix_sdk::deserialized_responses::ShieldState;
    match info?.verification_state.to_shield_state_lax() {
        ShieldState::Red { message, .. } => Some(Shield { red: true, message }),
        ShieldState::Grey { message, .. } => Some(Shield { red: false, message }),
        ShieldState::None => None,
    }
}

/// Someone's membership after a room event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberChange {
    pub user: OwnedUserId,
    pub joined: bool,
    /// Shown as "joined" only because the server didn't say what came
    /// before: it may just be a name or picture change by someone already in.
    pub guessed: bool,
}

impl HistoryItem {
    /// An event other apps don't show (see `hidden_item`).
    pub fn is_hidden_event(&self) -> bool {
        self.dev_only && self.body.starts_with("Hidden event (")
    }

    pub fn sender_label(&self) -> &str {
        self.sender_name.as_deref().unwrap_or(self.sender.localpart())
    }
}

/// What a message event means for the timeline.
pub enum Parsed {
    /// A new message: body, whether it's real text, reply target, attachment.
    New { body: String, is_text: bool, reply_to: Option<OwnedEventId>, media: Option<Media>, thread: Option<OwnedEventId>, pills: Vec<(String, String)> },
    /// An edit of an earlier message.
    Edit { target: OwnedEventId, body: String },
}

/// Whether a file message's text is a caption, not the stand-in
/// [`message_body`] gives files without one.
pub fn is_caption(body: &str) -> bool {
    !matches!(body, "Sent an image" | "Sent a video" | "Sent audio" | "Sent a sticker" | "")
        && !body.starts_with("Sent a file: ")
        && !is_undecryptable(body)
}

/// Readable text for a message, and whether it is real text (not a label).
/// The body to show: as sent, unless only the formatted text has folds
/// (`<details>`, as some apps and bots send), when it's that text made
/// plain with the folds kept, so they can be drawn.
fn with_details(body: &str, formatted: Option<&matrix_sdk::ruma::events::room::message::FormattedBody>) -> String {
    match formatted {
        Some(f) if f.body.to_ascii_lowercase().contains("<details") && !body.to_ascii_lowercase().contains("<details") => {
            let text = details_text(&f.body);
            if text.trim().is_empty() { body.to_owned() } else { text }
        }
        _ => body.to_owned(),
    }
}

/// HTML as the Markdown-ish text bodies are: tags dropped but for
/// `<details>` and `<summary>`, paragraphs and lines kept, bold, italic
/// and code marked, list items as `- `.
fn details_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    let mut pre = false;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('>') else {
            rest = "";
            break;
        };
        let raw = &rest[i..i + j + 1];
        let closing = raw.starts_with("</");
        let tag = raw.trim_start_matches('<').trim_start_matches('/').split(|c: char| c.is_whitespace() || c == '/' || c == '>').next().unwrap_or_default().to_ascii_lowercase();
        let line = |out: &mut String| {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
        };
        match tag.as_str() {
            "details" | "summary" => {
                if !closing || tag == "details" {
                    line(&mut out);
                }
                out.push_str(&if closing { format!("</{tag}>") } else { format!("<{tag}>") });
                if closing {
                    out.push('\n');
                }
            }
            "br" => out.push('\n'),
            "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "tr" | "blockquote" | "ul" | "ol" | "table" => {
                line(&mut out);
                if !closing && matches!(tag.as_str(), "h1" | "h2" | "h3") {
                    out.push_str("### ");
                }
            }
            "li" if !closing => {
                line(&mut out);
                out.push_str("- ");
            }
            "pre" => {
                line(&mut out);
                out.push_str("```\n");
                pre = !closing;
                if closing {
                    out.push('\n');
                }
            }
            "b" | "strong" => out.push_str("**"),
            "i" | "em" => out.push('*'),
            "del" | "s" | "strike" => out.push_str("~~"),
            "code" if !pre => out.push('`'),
            _ => {}
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&nbsp;", " ").replace("&amp;", "&").trim().to_owned()
}

pub fn message_body(m: &MessageType) -> (String, bool) {
    match m {
        MessageType::Text(t) => (with_details(&t.body, t.formatted.as_ref()), true),
        MessageType::Notice(t) => (with_details(&t.body, t.formatted.as_ref()), true),
        MessageType::Emote(t) => (format!("* {}", t.body), true),
        // A caption, when the file has one, shows under it.
        MessageType::Image(c) => (
            c.caption()
                .map_or_else(|| "Sent an image".into(), str::to_owned),
            false,
        ),
        MessageType::Video(c) => (
            c.caption()
                .map_or_else(|| "Sent a video".into(), str::to_owned),
            false,
        ),
        MessageType::Audio(c) => (
            c.caption()
                .map_or_else(|| "Sent audio".into(), str::to_owned),
            false,
        ),
        MessageType::File(f) => (
            f.caption()
                .map_or_else(|| format!("Sent a file: {}", f.body), str::to_owned),
            false,
        ),
        MessageType::Location(_) => ("Shared a location".into(), false),
        other => (other.body().to_owned(), true),
    }
}

/// A sticker someone sent (`m.sticker`): shown as its picture.
pub fn parse_sticker(c: &matrix_sdk::ruma::events::sticker::StickerEventContent) -> Parsed {
    let u = |v: Option<UInt>| v.map(u64::from);
    let (reply_to, thread) = match &c.relates_to {
        Some(Relation::Reply(r)) => (Some(r.in_reply_to.event_id.clone()), None),
        Some(Relation::Thread(t)) => (t.in_reply_to.as_ref().filter(|_| !t.is_falling_back).map(|r| r.event_id.clone()), Some(t.event_id.clone())),
        _ => (None, None),
    };
    let media = Media {
        kind: MediaKind::Image,
        source: c.source.clone().into(),
        thumbnail: c.info.thumbnail_source.clone(),
        name: c.body.clone(),
        mime: c.info.mimetype.clone(),
        size: u(c.info.size),
        width: u(c.info.width),
        height: u(c.info.height),
        linked: false,
        duration: None,
    };
    Parsed::New { body: "Sent a sticker".into(), is_text: false, reply_to, media: Some(media), thread, pills: Vec::new() }
}

pub(crate) fn media_of(m: &MessageType) -> Option<Media> {
    let u = |v: Option<UInt>| v.map(u64::from);
    Some(match m {
        MessageType::Image(c) => Media {
            kind: MediaKind::Image,
            source: c.source.clone(),
            thumbnail: c.info.as_ref().and_then(|i| i.thumbnail_source.clone()),
            name: c.filename().to_owned(),
            mime: c.info.as_ref().and_then(|i| i.mimetype.clone()),
            size: c.info.as_ref().and_then(|i| u(i.size)),
            width: c.info.as_ref().and_then(|i| u(i.width)),
            height: c.info.as_ref().and_then(|i| u(i.height)),
            linked: false,
            duration: None,
        },
        MessageType::Video(c) => Media {
            kind: MediaKind::Video,
            source: c.source.clone(),
            thumbnail: c.info.as_ref().and_then(|i| i.thumbnail_source.clone()),
            name: c.filename().to_owned(),
            mime: c.info.as_ref().and_then(|i| i.mimetype.clone()),
            size: c.info.as_ref().and_then(|i| u(i.size)),
            width: None,
            height: None,
            linked: false,
            duration: c.info.as_ref().and_then(|i| i.duration),
        },
        MessageType::Audio(c) => Media {
            kind: MediaKind::Audio,
            source: c.source.clone(),
            thumbnail: None,
            name: c.filename().to_owned(),
            mime: c.info.as_ref().and_then(|i| i.mimetype.clone()),
            size: c.info.as_ref().and_then(|i| u(i.size)),
            width: None,
            height: None,
            linked: false,
            duration: c.info.as_ref().and_then(|i| i.duration),
        },
        // An SVG is sent as a file by most apps, and so is any picture sent
        // "as a file": shown as a picture.
        MessageType::File(c) => Media {
            kind: {
                let (mime, name) = (c.info.as_ref().and_then(|i| i.mimetype.as_deref()), c.filename());
                if crate::files::is_svg(mime, name) || crate::files::is_picture_file(mime, name) { MediaKind::Image } else { MediaKind::File }
            },
            source: c.source.clone(),
            thumbnail: c.info.as_ref().and_then(|i| i.thumbnail_source.clone()),
            name: c.filename().to_owned(),
            mime: c.info.as_ref().and_then(|i| i.mimetype.clone()),
            size: c.info.as_ref().and_then(|i| u(i.size)),
            width: None,
            height: None,
            linked: false,
            duration: None,
        },
        _ => return None,
    })
}

/// A file shown from a message that is only its link; a plain file until
/// its server says what it is.
pub fn linked_media(mxc: OwnedMxcUri) -> Media {
    Media {
        kind: MediaKind::File,
        name: mxc.media_id().unwrap_or("file").to_owned(),
        source: MediaSource::Plain(mxc),
        thumbnail: None,
        mime: None,
        size: None,
        width: None,
        height: None,
        linked: true,
        duration: None,
    }
}

/// Drops the "> <@user> quoted text" fallback older clients put at the top of replies.
fn strip_reply_fallback(body: &str) -> String {
    if !body.starts_with("> ") {
        return body.to_owned();
    }
    let mut lines = body.lines().peekable();
    while lines.peek().is_some_and(|l| l.starts_with('>')) {
        lines.next();
    }
    while lines.peek().is_some_and(|l| l.trim().is_empty()) {
        lines.next();
    }
    lines.collect::<Vec<_>>().join("\n")
}

pub fn parse(content: &RoomMessageEventContent) -> Parsed {
    match &content.relates_to {
        Some(Relation::Replacement(r)) => Parsed::Edit { target: r.event_id.clone(), body: message_body(&r.new_content.msgtype).0 },
        rel => {
            let (mut body, is_text) = message_body(&content.msgtype);
            let (reply_to, thread) = match rel {
                Some(Relation::Reply(r)) => (Some(r.in_reply_to.event_id.clone()), None),
                // In a thread, `in_reply_to` is only a real reply when it isn't the fallback.
                Some(Relation::Thread(t)) => (t.in_reply_to.as_ref().filter(|_| !t.is_falling_back).map(|r| r.event_id.clone()), Some(t.event_id.clone())),
                _ => (None, None),
            };
            if reply_to.is_some() || thread.is_some() {
                body = strip_reply_fallback(&body);
            }
            let pills = match &content.msgtype {
                MessageType::Text(t) => t.formatted.as_ref().map(|f| pills_of(&f.body)).unwrap_or_default(),
                MessageType::Emote(t) => t.formatted.as_ref().map(|f| pills_of(&f.body)).unwrap_or_default(),
                MessageType::Notice(t) => t.formatted.as_ref().map(|f| pills_of(&f.body)).unwrap_or_default(),
                _ => Vec::new(),
            };
            let media = media_of(&content.msgtype).or_else(|| match (&content.msgtype, crate::files::parse_link(&body)) {
                (MessageType::Text(_), Some(crate::files::FileLink::Media(mxc))) => Some(linked_media(mxc)),
                _ => None,
            });
            Parsed::New { body, is_text, reply_to, media, thread, pills }
        }
    }
}

pub async fn rooms(client: &Client) -> Vec<RoomSummary> {
    let mut out = Vec::new();
    for (room, invite) in client
        .invited_rooms()
        .into_iter()
        .map(|r| (r, true))
        .chain(client.joined_rooms().into_iter().map(|r| (r, false)))
    {
        if !invite && room.create_content().is_none() {
            let r = room.clone();
            tokio::spawn(async move { check_room_type(&r).await });
        }
        let is_space = is_space(&room);
        out.push(RoomSummary {
            is_space,
            children: if is_space { space_children(&room).await } else { Vec::new() },
            room_id: room.room_id().to_owned(),
            name: room_name(&room).await,
            invite,
            avatar: room_avatar(&room).await,
            topic: room.topic(),
            encrypted: room.encryption_state().is_encrypted(),
            unread: crate::secure::unread(&room),
            unread_messages: crate::unread::count(room.own_user_id(), room.room_id()),
            members: room.joined_members_count(),
            latest: None,
            pinned: room.is_favourite(),
            direct: room.direct_targets_length() > 0,
        });
    }
    out
}

/// Rooms known to be spaces although their own state doesn't say so (yet):
/// right after joining, or when the server never sent the creation event.
static SPACES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<OwnedRoomId>>> = std::sync::LazyLock::new(Default::default);

/// Whether a room is a space (a folder of rooms) rather than a chat.
/// Remembers that this room is a space (one just made here).
pub fn mark_space(id: &matrix_sdk::ruma::RoomId) {
    SPACES.lock().unwrap().insert(id.to_owned());
}

pub fn is_space(room: &Room) -> bool {
    room.is_space() || SPACES.lock().unwrap().contains(room.room_id())
}

/// Asks the server what kind of room this is, when the local store has no
/// creation event for it (once per room). Spaces are remembered.
static TYPE_ASKED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<OwnedRoomId>>> = std::sync::LazyLock::new(Default::default);

/// Rooms, spaces and custom emoji remembered this run, forgotten (the last
/// vault was locked).
pub fn forget_all() {
    SPACES.lock().unwrap().clear();
    CHILDREN.lock().unwrap().clear();
    TYPE_ASKED.lock().unwrap().clear();
    CUSTOM_EMOJI.write().unwrap().clear();
}

pub async fn check_room_type(room: &Room) {
    use matrix_sdk::ruma::api::client::state::get_state_event_for_key::v3::Request;
    use matrix_sdk::ruma::events::StateEventType;
    if room.is_space() || !TYPE_ASKED.lock().unwrap().insert(room.room_id().to_owned()) {
        return;
    }
    let req = Request::new(room.room_id().to_owned(), StateEventType::RoomCreate, String::new());
    let Ok(resp) = room.client().send(req).await else { return };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(resp.event_or_content.get()) else { return };
    // The content, or (with `format=event`) a whole event holding it.
    let content = v.get("content").filter(|c| c.is_object()).unwrap_or(&v);
    if content.get("type").and_then(|t| t.as_str()) == Some("m.space") {
        SPACES.lock().unwrap().insert(room.room_id().to_owned());
    }
}

/// A room listed in a space, from the server.
#[derive(Debug, Clone)]
pub struct SpaceRoom {
    pub room_id: OwnedRoomId,
    pub name: String,
    pub topic: Option<String>,
    pub members: u64,
    pub avatar: Option<OwnedMxcUri>,
    pub is_space: bool,
    /// Servers that can help us join it.
    pub via: Vec<matrix_sdk::ruma::OwnedServerName>,
}

/// The rooms (and sub-spaces) a space lists, joined or not, in the space's
/// order. Uses the server's space hierarchy; if the server can't give it,
/// the space's own list (names unknown for rooms we aren't in).
///
/// Rooms we couldn't join anyway are left out (invite-only rooms for the
/// moderators, say): ones the hierarchy says need an invite we don't have,
/// or that only members of rooms we aren't in may join, and ones the
/// server left out of the hierarchy because we may not see them.
pub async fn space_rooms(space: &Room) -> Vec<SpaceRoom> {
    use matrix_sdk::ruma::api::client::space::get_hierarchy::v1::Request;
    let order = read_space_children_via(space).await;
    let mut req = Request::new(space.room_id().to_owned());
    req.max_depth = Some(UInt::from(1u32));
    req.limit = Some(UInt::from(200u32));
    let mut found: HashMap<OwnedRoomId, SpaceRoom> = HashMap::new();
    let mut closed: std::collections::HashSet<OwnedRoomId> = std::collections::HashSet::new();
    let client = space.client();
    // In it, or invited: always shown.
    let ours = |id: &OwnedRoomId| client.get_room(id).is_some_and(|r| matches!(r.state(), matrix_sdk::RoomState::Joined | matrix_sdk::RoomState::Invited));
    let mut listed = false;
    match client.send(req).await {
        Ok(resp) => {
            // Only a whole answer says what was left out.
            listed = resp.next_batch.is_none();
            for chunk in resp.rooms {
                let r = chunk.summary;
                if r.room_id == space.room_id() {
                    continue;
                }
                if !ours(&r.room_id) && !joinable(&client, &r.join_rule) {
                    closed.insert(r.room_id);
                    continue;
                }
                let is_space = r.room_type == Some(matrix_sdk::ruma::room::RoomType::Space);
                if is_space {
                    SPACES.lock().unwrap().insert(r.room_id.clone());
                }
                let name = r.name.clone().or_else(|| r.canonical_alias.as_ref().map(|a| a.to_string())).unwrap_or_else(|| r.room_id.to_string());
                found.insert(r.room_id.clone(), SpaceRoom { name, topic: r.topic, members: r.num_joined_members.into(), avatar: r.avatar_url, is_space, via: Vec::new(), room_id: r.room_id });
            }
        }
        Err(e) => tracing::debug!(space = %space.room_id(), "no space hierarchy: {e}"),
    }
    let mut out = Vec::new();
    for (id, via) in order {
        // Not ours, and the server either said it's closed or wouldn't show it to us.
        if !ours(&id) && (closed.contains(&id) || (listed && !found.contains_key(&id))) {
            continue;
        }
        let mut r = found.remove(&id).unwrap_or_else(|| {
            // Not in the hierarchy: what we know locally.
            let local = client.get_room(&id);
            SpaceRoom {
                name: local.as_ref().and_then(|r| r.cached_display_name().map(|n| n.to_string())).unwrap_or_else(|| id.to_string()),
                topic: local.as_ref().and_then(|r| r.topic()),
                members: local.as_ref().map_or(0, |r| r.joined_members_count()),
                avatar: local.as_ref().and_then(|r| r.avatar_url()),
                is_space: local.as_ref().is_some_and(is_space),
                via: Vec::new(),
                room_id: id.clone(),
            }
        });
        r.via = via;
        out.push(r);
    }
    // Rooms the hierarchy lists that our copy of the space doesn't yet.
    out.extend(found.into_values());
    out
}

/// Whether we could join a room with this rule without being invited:
/// anyone may, or members of a room we're in may, or we may ask (knock).
fn joinable(client: &Client, rule: &matrix_sdk::ruma::room::JoinRuleSummary) -> bool {
    use matrix_sdk::ruma::room::JoinRuleSummary as J;
    let member_of = |r: &matrix_sdk::ruma::room::RestrictedSummary| {
        r.allowed_room_ids.iter().any(|id| client.get_room(id).is_some_and(|x| x.state() == matrix_sdk::RoomState::Joined))
    };
    match rule {
        J::Public | J::Knock | J::KnockRestricted(_) => true,
        J::Restricted(r) => member_of(r),
        J::Invite | J::Private => false,
        _ => true,
    }
}

/// Joins a room listed in a space, through the servers the space gave.
pub async fn join_listed(client: &Client, room: &SpaceRoom) -> Result<Room> {
    let mut via = room.via.clone();
    if let Some(s) = room.room_id.server_name() {
        via.push(s.to_owned());
    }
    via.dedup();
    let target: &matrix_sdk::ruma::RoomOrAliasId = (&*room.room_id).into();
    let joined = join_patiently(client, target, &via).await?;
    check_room_type(&joined).await;
    Ok(joined)
}

/// The rooms a space lists, remembered for a little while: the room list
/// is redrawn often and this reads the space's state from the store.
type Children = (std::time::Instant, Vec<OwnedRoomId>);
static CHILDREN: std::sync::LazyLock<std::sync::Mutex<HashMap<OwnedRoomId, Children>>> = std::sync::LazyLock::new(Default::default);

/// A space's rooms changed here: read them again.
pub fn space_changed(space: &RoomId) {
    CHILDREN.lock().unwrap().remove(space);
}

async fn space_children(space: &Room) -> Vec<OwnedRoomId> {
    use std::time::{Duration, Instant};
    if let Some((t, kids)) = CHILDREN.lock().unwrap().get(space.room_id())
        && t.elapsed() < Duration::from_secs(20)
    {
        return kids.clone();
    }
    let kids = read_space_children(space).await;
    // Nothing yet is usually the space's state not synced yet (just after
    // unlocking): not kept, or the space shows no rooms for the next 20 s.
    if !kids.is_empty() {
        CHILDREN.lock().unwrap().insert(space.room_id().to_owned(), (Instant::now(), kids.clone()));
    }
    kids
}

/// The rooms a space lists (`m.space.child` events that still have a
/// `via`; an empty one means the room was taken out), by their `order`.
pub async fn read_space_children(space: &Room) -> Vec<OwnedRoomId> {
    read_space_children_via(space).await.into_iter().map(|(id, _)| id).collect()
}

/// [`read_space_children`] with each room's `via` servers.
async fn read_space_children_via(space: &Room) -> Vec<(OwnedRoomId, Vec<matrix_sdk::ruma::OwnedServerName>)> {
    use matrix_sdk::deserialized_responses::SyncOrStrippedState;
    use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;
    let Ok(events) = space.get_state_events_static::<SpaceChildEventContent>().await else { return Vec::new() };
    type Kid = (Option<String>, MilliSecondsSinceUnixEpoch, OwnedRoomId, Vec<matrix_sdk::ruma::OwnedServerName>);
    let mut kids: Vec<Kid> = events
        .into_iter()
        .filter_map(|raw| match raw.deserialize().ok()? {
            SyncOrStrippedState::Sync(SyncStateEvent::Original(e)) if !e.content.via.is_empty() => {
                let order = e.content.order.as_ref().map(|o| o.as_str().to_owned()).filter(|o| o.len() <= 50 && o.bytes().all(|b| (0x20..=0x7e).contains(&b)));
                Some((order, e.origin_server_ts, e.state_key, e.content.via))
            }
            _ => None,
        })
        .collect();
    // Ordered ones first, by `order`; the rest by when they were added.
    kids.sort_by(|a, b| match (&a.0, &b.0) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.1.cmp(&b.1),
    });
    kids.into_iter().map(|k| (k.2, k.3)).collect()
}

/// The room's name; uses the name cached by the last sync when there is one
/// (computing it from members is slow on big accounts).
pub async fn room_name(room: &Room) -> String {
    // Its own name first: one opened after the sync (see
    // `secure::repair_hidden_state`) isn't in the cached one yet.
    if let Some(n) = room.name().filter(|n| !n.trim().is_empty()) {
        return plain_name(&n);
    }
    let name = match room.cached_display_name() {
        Some(n) => n.to_string(),
        None => match room.display_name().await {
            Ok(n) => n.to_string(),
            Err(_) => return room.room_id().to_string(),
        },
    };
    plain_name(&name)
}

/// A room's picture: its own, or for a chat with one other person (a DM,
/// or a room of two) without one, theirs, as other clients show it.
pub async fn room_avatar(room: &Room) -> Option<OwnedMxcUri> {
    if let Some(a) = room.avatar_url() {
        return Some(a);
    }
    let me = room.own_user_id().to_owned();
    let mut other = room.direct_targets().iter().find_map(|t| t.as_user_id().filter(|u| u.as_str() != me.as_str()).map(ToOwned::to_owned));
    if other.is_none() && room.active_members_count() <= 2 {
        other = room.heroes().await.into_iter().map(|h| h.user_id).find(|u| *u != me);
    }
    member_profile(room, &other?).await.1
}

/// Display name and avatar of a room member, from the local store.
pub async fn member_profile(room: &Room, user: &UserId) -> (Option<String>, Option<OwnedMxcUri>) {
    match room.get_member_no_sync(user).await {
        // Names are free text: no direction overrides or invisible characters.
        Ok(Some(m)) => (m.display_name().map(plain_name).filter(|n| !n.trim().is_empty()), m.avatar_url().map(ToOwned::to_owned)),
        _ => (None, None),
    }
}

/// How far someone has read in a room (their public read receipt).
#[derive(Debug, Clone)]
pub struct ReadMark {
    pub user: OwnedUserId,
    pub name: Option<String>,
    pub avatar: Option<OwnedMxcUri>,
    pub event_id: OwnedEventId,
    pub ts: Option<MilliSecondsSinceUnixEpoch>,
}

/// Everyone else's latest read receipt in `room`, from the local store (no
/// network). Private receipts aren't shared, so those readers don't show.
pub async fn read_marks(room: &Room) -> Vec<ReadMark> {
    use matrix_sdk::ruma::events::receipt::{ReceiptThread, ReceiptType};
    let me = room.own_user_id();
    let Ok(members) = room.members_no_sync(matrix_sdk::RoomMemberships::JOIN).await else { return Vec::new() };
    let mut out = Vec::new();
    for m in members.iter().filter(|m| m.user_id() != me).take(300) {
        let mut best: Option<(OwnedEventId, matrix_sdk::ruma::events::receipt::Receipt)> = None;
        for thread in [ReceiptThread::Unthreaded, ReceiptThread::Main] {
            if let Ok(Some(r)) = room.load_user_receipt(ReceiptType::Read, &thread, m.user_id()).await
                && best.as_ref().is_none_or(|b| b.1.ts < r.1.ts)
            {
                best = Some(r);
            }
        }
        if let Some((event_id, receipt)) = best {
            out.push(ReadMark {
                user: m.user_id().to_owned(),
                name: m.display_name().map(str::to_owned),
                avatar: m.avatar_url().map(ToOwned::to_owned),
                event_id,
                ts: receipt.ts,
            });
        }
    }
    out
}

/// Where this account last read `room` up to: its own newest read receipt
/// (public or private, from any of its devices), from the local store.
pub async fn own_read(room: &Room) -> Option<(OwnedEventId, Option<MilliSecondsSinceUnixEpoch>)> {
    use matrix_sdk::ruma::events::receipt::{ReceiptThread, ReceiptType};
    let me = room.own_user_id();
    let mut best: Option<(OwnedEventId, matrix_sdk::ruma::events::receipt::Receipt)> = None;
    for kind in [ReceiptType::Read, ReceiptType::ReadPrivate] {
        for thread in [ReceiptThread::Unthreaded, ReceiptThread::Main] {
            if let Ok(Some(r)) = room.load_user_receipt(kind.clone(), &thread, me).await
                && best.as_ref().is_none_or(|b| b.1.ts < r.1.ts)
            {
                best = Some(r);
            }
        }
    }
    best.map(|(id, r)| (id, r.ts))
}

/// A page of history, oldest first, and the token for the page before it.
#[derive(Clone)]
pub struct Page {
    pub items: Vec<HistoryItem>,
    /// Emoji reactions seen on this page (to messages on it or elsewhere).
    pub reactions: Vec<Reaction>,
    pub older: Option<String>,
    /// Messages (and reactions) on this page that were deleted: whatever
    /// copy is already shown or kept must go too.
    pub gone: Vec<OwnedEventId>,
    /// Poll votes and ends seen on this page.
    pub votes: Vec<crate::polls::Vote>,
}

/// One person's emoji reaction to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    /// The reaction event itself (redacting it takes the reaction back).
    pub event_id: OwnedEventId,
    pub target: OwnedEventId,
    pub key: String,
    pub sender: OwnedUserId,
}

/// Messages before `from` (or the newest ones when `from` is `None`). Edits
/// are applied and deleted messages left out.
///
/// Room events (joins, renames, …) come back as notices. Pages holding no
/// messages are skipped over (up to a few requests), and `older` is `None`
/// once the start of the room (or of what we may see) is reached, so
/// "load older" only shows when there is something to load.
pub async fn history(room: &Room, from: Option<String>, limit: u32) -> Result<Page> {
    history_within(room, from, limit, 5).await
}

/// [`history`] asking the server at most `requests` times.
pub async fn history_within(room: &Room, from: Option<String>, limit: u32, requests: usize) -> Result<Page> {
    let mut out = Vec::new();
    let mut reactions = Vec::new();
    let mut gone = Vec::new();
    let mut votes = Vec::new();
    let mut from = from;
    let mut saw_create = false;
    for _ in 0..requests.max(1) {
        let (mut items, mut r, older, created, mut g, mut v) = history_page(room, from.clone(), limit).await?;
        gone.append(&mut g);
        votes.append(&mut v);
        saw_create |= created;
        reactions.append(&mut r);
        items.append(&mut out);
        out = items;
        let more = older.is_some() && older != from;
        from = older;
        if !more {
            from = None;
            break;
        }
        if out.iter().filter(|i| !i.notice).count() >= (limit as usize / 2).max(1) {
            break;
        }
    }
    // The server stopped before the room's start: it hides what came before
    // we joined (or were invited). Say so, since keys can't bring it back.
    if from.is_none() && !saw_create {
        use matrix_sdk::ruma::events::room::history_visibility::HistoryVisibility;
        let text = match room.history_visibility_or_default() {
            HistoryVisibility::Joined => Some(hidden_history("joined")),
            HistoryVisibility::Invited => Some(hidden_history("were invited")),
            // History is open to members, but the server gave nothing older.
            _ => Some(
                "No older messages came from your server. The room lets members see its history, but your \
                 server couldn't get it from the room's other servers (they may be offline or slow)."
                    .to_owned(),
            ),
        };
        if let (Some(text), Ok(id)) = (text, OwnedEventId::try_from("$whisker-history-start")) {
            let ts = out.first().map_or(0u64, |m| u64::from(m.ts.get()).saturating_sub(1));
            out.insert(
                0,
                HistoryItem {
                    bot: false,
                    event_id: id,
                    sender: room.own_user_id().to_owned(),
                    sender_name: None,
                    sender_avatar: None,
                    body: text,
                    ts: MilliSecondsSinceUnixEpoch(UInt::new(ts).unwrap_or_default()),
                    reply_to: None,
                    media: None,
                    edited: false,
                    notice: true,
                    member: None,
                    thread: None,
                    pills: Vec::new(),
                    shield: None,
                    details: Vec::new(),
                    dev_only: false,
                    poll: None,
                },
            );
        }
    }
    Ok(Page { items: out, reactions, older: from, gone, votes })
}

/// One `/messages` request: its items, oldest first, and the token for the
/// page before (`None` at the start of the room).
fn hidden_history(when: &str) -> String {
    format!(
        "Earlier messages are hidden: this room only shows members its history from when they {when}. \
         The server doesn't send older messages to you, so importing keys can't bring them back. \
         A room admin can change this (History: all members) for messages sent from now on."
    )
}

/// How long one page of history may take.
const HISTORY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);

/// Also says whether the room's creation event was on it.
#[allow(clippy::type_complexity)]
#[allow(clippy::type_complexity)]
async fn history_page(room: &Room, from: Option<String>, limit: u32) -> Result<(Vec<HistoryItem>, Vec<Reaction>, Option<String>, bool, Vec<OwnedEventId>, Vec<crate::polls::Vote>)> {
    let mut opts = MessagesOptions::backward();
    opts.limit = UInt::from(limit);
    opts.from = from;
    // The SDK retries a server error for ever; a server in the room being
    // down would leave this waiting (and "Loading…" up) indefinitely.
    let msgs = tokio::time::timeout(HISTORY_TIMEOUT, room.messages(opts))
        .await
        .map_err(|_| anyhow::anyhow!("the server took too long to send older messages"))??;
    let mut out = Vec::new();
    let mut edits: HashMap<(OwnedEventId, OwnedUserId), String> = HashMap::new();
    let mut profiles: HashMap<OwnedUserId, (Option<String>, Option<OwnedMxcUri>)> = HashMap::new();
    // Names and pictures of this page's senders, as the server sends them
    // along. Members are loaded lazily, so people who haven't spoken lately
    // often aren't saved here yet; what's saved is used first.
    for raw in &msgs.state {
        use matrix_sdk::ruma::events::{AnyStateEvent, StateEvent};
        let Ok(AnyStateEvent::RoomMember(StateEvent::Original(m))) = raw.deserialize() else { continue };
        let Ok(user) = OwnedUserId::try_from(m.state_key.as_str()) else { continue };
        let saved = member_profile(room, &user).await;
        let p = if saved.0.is_some() || saved.1.is_some() {
            saved
        } else {
            (m.content.displayname.as_deref().map(plain_name).filter(|n| !n.trim().is_empty()), m.content.avatar_url)
        };
        profiles.insert(user, p);
    }
    // No `end` token, or a page with nothing on it, means the server has
    // nothing older: either the start of the room or the start of what we're
    // allowed to see (some servers hand out a token even then). A short page
    // with a token isn't the end: the server may still be fetching older
    // messages from the room's other servers.
    let mut at_start = msgs.end.is_none() || msgs.chunk.is_empty();
    let mut created = false;
    let mut reactions = Vec::new();
    let mut gone = Vec::new();
    let mut votes = Vec::new();
    // A secure room's own events, oldest first: the room secrets handed
    // out open the sealed messages after them.
    let mut taken = Vec::with_capacity(msgs.chunk.len());
    for ev in msgs.chunk.iter().rev() {
        taken.push(crate::secure::take(room, ev.raw(), ev.encryption_info().map(|i| &**i)).await);
    }
    taken.reverse();
    // Newest first: an edit is seen before the message it changes.
    for (ev, taken) in msgs.chunk.iter().zip(taken) {
        let opened;
        let raw = match taken {
            crate::secure::Taken::Plain => ev.raw(),
            crate::secure::Taken::Opened(r) => {
                opened = r;
                &opened
            }
            crate::secure::Taken::Used => {
                // Housekeeping of the lock: kept for "Show hidden events".
                if crate::secure::is_housekeeping(ev.raw())
                    && let Some(item) = hidden_item(room, ev.raw(), &mut profiles).await
                {
                    out.push(item);
                }
                continue;
            }
            t @ (crate::secure::Taken::Waiting | crate::secure::Taken::Unsealed | crate::secure::Taken::Untrusted) => {
                let body = match t {
                            crate::secure::Taken::Waiting => crate::secure::WAITING,
                            crate::secure::Taken::Untrusted => crate::secure::UNTRUSTED,
                            _ => crate::secure::UNSEALED,
                        };
                let (Ok(Some(event_id)), Ok(Some(sender)), Ok(Some(ts))) =
                    (ev.raw().get_field::<OwnedEventId>("event_id"), ev.raw().get_field::<OwnedUserId>("sender"), ev.raw().get_field::<MilliSecondsSinceUnixEpoch>("origin_server_ts"))
                else {
                    continue;
                };
                if !profiles.contains_key(&sender) {
                    profiles.insert(sender.clone(), member_profile(room, &sender).await);
                }
                let (sender_name, sender_avatar) = profiles[&sender].clone();
                out.push(HistoryItem {
                    bot: false,
                    edited: false,
                    body: body.to_owned(),
                    event_id,
                    sender,
                    sender_name,
                    sender_avatar,
                    ts,
                    reply_to: None,
                    media: None,
                    notice: false,
                    member: None,
                    thread: None,
                    pills: Vec::new(),
                    shield: shield(ev.encryption_info().map(|i| &**i)).or_else(|| crate::secure::off_note(ev.raw())),
                    details: Vec::new(),
                    dev_only: false,
                    poll: None,
                });
                continue;
            }
        };
        match poll_event(room, raw, &mut profiles).await {
            Some(PollEvent::Start(item)) => {
                let mut item = *item;
                item.shield = shield(ev.encryption_info().map(|i| &**i));
                out.push(item);
                continue;
            }
            Some(PollEvent::Vote(v)) => {
                votes.push(v);
                continue;
            }
            None => {}
        }
        let m = match raw.deserialize() {
            Ok(AnySyncTimelineEvent::MessageLike(m)) if m.is_redacted() => {
                gone.push(m.event_id().to_owned());
                continue;
            }
            Ok(AnySyncTimelineEvent::MessageLike(m)) => m,
            Ok(AnySyncTimelineEvent::State(_)) => {
                let Some(st) = state_event(raw) else { continue };
                created |= matches!(st, AnySyncStateEvent::RoomCreate(_));
                at_start |= created;
                if let Some(item) = state_notice(room, raw, &st, &mut profiles).await {
                    out.push(item);
                }
                continue;
            }
            // Doesn't read as the event it says it is: other apps show
            // nothing, so it can hide text.
            Err(_) => {
                if let Some(item) = hidden_item(room, raw, &mut profiles).await {
                    out.push(item);
                }
                continue;
            }
        };
        let (event_id, sender, ts, parsed) = match m {
            AnySyncMessageLikeEvent::Reaction(SyncMessageLikeEvent::Original(r)) => {
                reactions.push(Reaction { event_id: r.event_id, target: r.content.relates_to.event_id, key: r.content.relates_to.key, sender: r.sender });
                continue;
            }
            AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(m)) => {
                (m.event_id, m.sender, m.origin_server_ts, parse(&m.content))
            }
            AnySyncMessageLikeEvent::Sticker(SyncMessageLikeEvent::Original(m)) => (m.event_id, m.sender, m.origin_server_ts, parse_sticker(&m.content)),
            AnySyncMessageLikeEvent::RoomEncrypted(SyncMessageLikeEvent::Original(m)) => {
                let why = match &ev.kind {
                    matrix_sdk::deserialized_responses::TimelineEventKind::UnableToDecrypt { utd_info, .. } => undecryptable_reason(&utd_info.reason),
                    _ => "unknown reason".to_owned(),
                };
                let body = format!("{UNDECRYPTABLE} ({why})");
                (m.event_id, m.sender, m.origin_server_ts, Parsed::New { body, is_text: false, reply_to: None, media: None, thread: None, pills: Vec::new() })
            }
            _ => {
                if let Some(item) = hidden_item(room, raw, &mut profiles).await {
                    out.push(item);
                }
                continue;
            }
        };
        let (body, reply_to, media, thread, pills) = match parsed {
            // Keyed by who sent the edit: only the message's own sender's counts.
            Parsed::Edit { target, body } => {
                edits.entry((target, sender)).or_insert(body);
                continue;
            }
            Parsed::New { body, reply_to, media, thread, pills, .. } => (body, reply_to, media, thread, pills),
        };
        if !profiles.contains_key(&sender) {
            profiles.insert(sender.clone(), member_profile(room, &sender).await);
        }
        let (sender_name, sender_avatar) = profiles[&sender].clone();
        let edited = edits.remove(&(event_id.clone(), sender.clone()));
        out.push(HistoryItem {
            bot: is_bot_notice(raw),
            edited: edited.is_some(),
            body: edited.unwrap_or(body),
            event_id,
            sender,
            sender_name,
            sender_avatar,
            ts,
            reply_to,
            media,
            notice: false,
            member: None,
            thread,
            pills,
            shield: shield(ev.encryption_info().map(|i| &**i)).or_else(|| crate::secure::off_note(ev.raw())),
            details: Vec::new(),
            dev_only: false,
            poll: None,
        });
    }
    out.reverse();
    Ok((out, reactions, if at_start { None } else { msgs.end }, created, gone, votes))
}

/// An event other apps don't show, for "Show hidden events": a message
/// type they don't know (anyone can make one up and put text in it, and
/// other apps then show nothing), or a message that doesn't read as what it
/// says it is. Shown as a message with its type and text. Reactions,
/// deletions, deleted events and the kinds shown anyway are left out.
pub async fn hidden_item(
    room: &Room,
    raw: &matrix_sdk::ruma::serde::Raw<AnySyncTimelineEvent>,
    profiles: &mut HashMap<OwnedUserId, (Option<String>, Option<OwnedMxcUri>)>,
) -> Option<HistoryItem> {
    let kind = raw.get_field::<String>("type").ok().flatten()?;
    if raw.get_field::<serde_json::Value>("state_key").ok().flatten().is_some()
        || matches!(kind.as_str(), "m.reaction" | "m.room.redaction" | "m.room.encrypted")
        || crate::polls::is_poll_event(&kind)
    {
        return None;
    }
    // Messages and stickers that read fine are shown as they are.
    if matches!(kind.as_str(), "m.room.message" | "m.sticker") && matches!(raw.deserialize(), Ok(AnySyncTimelineEvent::MessageLike(_))) {
        return None;
    }
    let event_id = raw.get_field::<OwnedEventId>("event_id").ok().flatten()?;
    let sender = raw.get_field::<OwnedUserId>("sender").ok().flatten()?;
    let ts = raw.get_field::<MilliSecondsSinceUnixEpoch>("origin_server_ts").ok().flatten()?;
    let content = raw.get_field::<serde_json::Value>("content").ok().flatten().unwrap_or_default();
    // Deleted: nothing left to see.
    if content.as_object().is_none_or(|o| o.is_empty()) {
        return None;
    }
    let (media, thread) = hidden_parts(&content);
    // The post-quantum lock's housekeeping, said briefly (a handed-out
    // secret is kilobytes of key material).
    let housekeeping = match kind.as_str() {
        crate::pq::DEVICE_TYPE => Some(format!("said the post-quantum key of its session {}", content["device_id"].as_str().unwrap_or("?"))),
        crate::pq::KEYS_TYPE => Some(format!(
            "handed out a post-quantum room secret to {} session{}",
            content["to"].as_array().map_or(0, Vec::len),
            if content["to"].as_array().map_or(0, Vec::len) == 1 { "" } else { "s" }
        )),
        _ => None,
    };
    let text = match (&media, content.get("body").and_then(serde_json::Value::as_str)) {
        _ if housekeeping.is_some() => housekeeping.clone().unwrap_or_default(),
        // A file: its caption, if it has one, over the file itself.
        (Some((body, _)), _) => if is_caption(body) { body.clone() } else { String::new() },
        (None, Some(b)) => b.to_owned(),
        (None, None) => content.to_string(),
    };
    let text: String = text.chars().take(2000).collect();
    let media = media.map(|m| m.1);
    if !profiles.contains_key(&sender) {
        profiles.insert(sender.clone(), member_profile(room, &sender).await);
    }
    let (sender_name, sender_avatar) = profiles[&sender].clone();
    Some(HistoryItem {
        bot: false,
        event_id,
        sender,
        sender_name,
        sender_avatar,
        body: if text.is_empty() { format!("Hidden event ({kind})") } else { format!("Hidden event ({kind}): {text}") },
        ts,
        reply_to: None,
        media,
        edited: false,
        notice: false,
        member: None,
        thread,
        pills: Vec::new(),
        shield: None,
        details: Vec::new(),
        dev_only: true,
        poll: None,
    })
}

pub enum PollEvent {
    /// A poll, as a message.
    Start(Box<HistoryItem>),
    Vote(crate::polls::Vote),
}

/// A poll, or a vote in one (or its end), from a timeline event.
pub async fn poll_event(
    room: &Room,
    raw: &matrix_sdk::ruma::serde::Raw<AnySyncTimelineEvent>,
    profiles: &mut HashMap<OwnedUserId, (Option<String>, Option<OwnedMxcUri>)>,
) -> Option<PollEvent> {
    let kind = raw.get_field::<String>("type").ok().flatten()?;
    if !crate::polls::is_poll_event(&kind) {
        return None;
    }
    let event_id = raw.get_field::<OwnedEventId>("event_id").ok().flatten()?;
    let sender = raw.get_field::<OwnedUserId>("sender").ok().flatten()?;
    let ts = raw.get_field::<MilliSecondsSinceUnixEpoch>("origin_server_ts").ok().flatten()?;
    let content = raw.get_field::<serde_json::Value>("content").ok().flatten()?;
    if let Some(v) = crate::polls::parse_vote(&kind, &content, event_id.clone(), sender.clone(), ts) {
        return Some(PollEvent::Vote(v));
    }
    let poll = crate::polls::parse_start(&kind, &content)?;
    if !profiles.contains_key(&sender) {
        profiles.insert(sender.clone(), member_profile(room, &sender).await);
    }
    let (sender_name, sender_avatar) = profiles[&sender].clone();
    Some(PollEvent::Start(Box::new(HistoryItem {
        bot: false,
        event_id,
        sender,
        sender_name,
        sender_avatar,
        body: poll.question.clone(),
        ts,
        reply_to: None,
        media: None,
        edited: false,
        notice: false,
        member: None,
        thread: content.get("m.relates_to").filter(|r| r.get("rel_type").and_then(|t| t.as_str()) == Some("m.thread")).and_then(|r| OwnedEventId::try_from(r.get("event_id")?.as_str()?).ok()),
        pills: Vec::new(),
        shield: None,
        details: Vec::new(),
        dev_only: false,
        poll: Some(Box::new(poll)),
    })))
}

/// A room (state) event from the timeline. Reads `prev_content` from the top
/// of the event too (where older servers put it) when `unsigned` has none:
/// without it, every name or picture change looks like a fresh join.
pub fn state_event(raw: &matrix_sdk::ruma::serde::Raw<AnySyncTimelineEvent>) -> Option<AnySyncStateEvent> {
    // Messages (most of what syncs) have no state key: not parsed in full.
    raw.get_field::<serde::de::IgnoredAny>("state_key").ok().flatten()?;
    let parsed = match raw.deserialize().ok()? {
        AnySyncTimelineEvent::State(st) => st,
        AnySyncTimelineEvent::MessageLike(_) => return None,
    };
    let needs_prev = matches!(&parsed, AnySyncStateEvent::RoomMember(SyncStateEvent::Original(e)) if e.prev_content().is_none());
    if !needs_prev {
        return Some(parsed);
    }
    let mut v: serde_json::Value = serde_json::from_str(raw.json().get()).ok()?;
    let Some(prev) = v.get("prev_content").cloned() else { return Some(parsed) };
    let unsigned = v.as_object_mut()?.entry("unsigned").or_insert_with(|| serde_json::json!({}));
    unsigned.as_object_mut()?.insert("prev_content".into(), prev);
    serde_json::from_value(v).ok().or(Some(parsed))
}

/// A room event as a timeline notice, with what it changed (developer mode
/// shows that). One with no sentence of its own comes back too, as "Alice
/// sent m.room.x", for developer mode only.
pub async fn state_notice(
    room: &Room,
    raw: &matrix_sdk::ruma::serde::Raw<AnySyncTimelineEvent>,
    ev: &AnySyncStateEvent,
    profiles: &mut HashMap<OwnedUserId, (Option<String>, Option<OwnedMxcUri>)>,
) -> Option<HistoryItem> {
    let details = crate::notices::changes(raw.json().get());
    if let Some(mut item) = notice_item(room, ev, profiles).await {
        item.details = details;
        return Some(item);
    }
    if !profiles.contains_key(ev.sender()) {
        profiles.insert(ev.sender().to_owned(), member_profile(room, ev.sender()).await);
    }
    let (sender_name, sender_avatar) = profiles.get(ev.sender()).cloned().unwrap_or_default();
    let who = sender_name.clone().unwrap_or_else(|| ev.sender().localpart().to_owned());
    Some(HistoryItem {
        bot: false,
        event_id: ev.event_id().to_owned(),
        sender: ev.sender().to_owned(),
        sender_name,
        sender_avatar,
        body: format!("{who} sent {}", ev.event_type()),
        ts: ev.origin_server_ts(),
        reply_to: None,
        media: None,
        edited: false,
        notice: true,
        member: None,
        thread: None,
        pills: Vec::new(),
        shield: None,
        details,
        dev_only: true,
        poll: None,
    })
}

/// A room event as a timeline notice ("Alice joined"), if it's worth one.
pub async fn notice_item(
    room: &Room,
    ev: &AnySyncStateEvent,
    profiles: &mut HashMap<OwnedUserId, (Option<String>, Option<OwnedMxcUri>)>,
) -> Option<HistoryItem> {
    let mut users = vec![ev.sender().to_owned()];
    if let Ok(target) = OwnedUserId::try_from(ev.state_key()) {
        users.push(target);
    }
    for u in &users {
        if !profiles.contains_key(u) {
            profiles.insert(u.clone(), member_profile(room, u).await);
        }
    }
    let body = crate::notices::describe(ev, |id| {
        users
            .iter()
            .find(|u| u.as_str() == id)
            .and_then(|u| profiles.get(u).and_then(|p| p.0.clone()))
            .unwrap_or_else(|| id.trim_start_matches('@').split(':').next().unwrap_or(id).to_owned())
    })?;
    let (sender_name, sender_avatar) = profiles.get(ev.sender()).cloned().unwrap_or_default();
    let member = match ev {
        AnySyncStateEvent::RoomMember(SyncStateEvent::Original(e)) => Some(MemberChange {
            user: e.state_key.clone(),
            joined: e.content.membership == MembershipState::Join,
            guessed: e.content.membership == MembershipState::Join && e.prev_content().is_none(),
        }),
        _ => None,
    };
    Some(HistoryItem {
        bot: false,
        event_id: ev.event_id().to_owned(),
        sender: ev.sender().to_owned(),
        sender_name,
        sender_avatar,
        body,
        ts: ev.origin_server_ts(),
        // A pin change: the message it's about (a click goes to it).
        reply_to: crate::notices::pin_target(ev),
        media: None,
        edited: false,
        notice: true,
        member,
        thread: None,
        pills: Vec::new(),
        shield: None,
        details: Vec::new(),
        dev_only: false,
        poll: None,
    })
}

/// One message's sender name and text, asked of the server: for a reply to
/// a message that isn't among the loaded ones.
pub async fn message_text(room: &Room, id: &EventId) -> Result<(String, String)> {
    let ev = room.event(id, None).await?;
    let raw = match crate::secure::opened(room, &ev).await {
        Ok(r) => r,
        Err(e) => {
            let sender = ev.raw().get_field::<OwnedUserId>("sender").ok().flatten().ok_or(e)?;
            let name = member_profile(room, &sender).await.0.unwrap_or_else(|| sender.localpart().to_owned());
            return Ok((name, crate::secure::WAITING.to_owned()));
        }
    };
    let (sender, body) = match raw.deserialize()? {
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(m))) => {
            let (Parsed::New { body, .. } | Parsed::Edit { body, .. }) = parse(&m.content);
            (m.sender, body)
        }
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Sticker(SyncMessageLikeEvent::Original(m))) => {
            let (Parsed::New { body, .. } | Parsed::Edit { body, .. }) = parse_sticker(&m.content);
            (m.sender, body)
        }
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomEncrypted(SyncMessageLikeEvent::Original(m))) => (m.sender, UNDECRYPTABLE.to_owned()),
        _ => bail!("that isn't a message"),
    };
    let name = member_profile(room, &sender).await.0.unwrap_or_else(|| sender.localpart().to_owned());
    Ok((name, body))
}

/// Downloads media (decrypting it if needed). With `thumb`, asks the server
/// for a small version; encrypted media has no server thumbnails, so then
/// the full file comes back. Cached in the account's encrypted media store.
pub async fn download(client: &Client, source: &MediaSource, thumb: Option<u32>) -> Result<Vec<u8>> {
    let format = match (source, thumb) {
        (MediaSource::Plain(_), Some(px)) => MediaFormat::Thumbnail(MediaThumbnailSettings::new(UInt::from(px), UInt::from(px))),
        _ => MediaFormat::File,
    };
    let thumbnail = matches!(format, MediaFormat::Thumbnail(_));
    let req = MediaRequestParameters { source: source.clone(), format };
    let bytes = match client.media().get_media_content(&req, true).await {
        Ok(b) => b,
        // The server couldn't make a small copy (some can't for another
        // server's files, matrix.org's among them, though they pass the file
        // itself on): the picture itself, made small here.
        Err(e) if thumbnail => {
            tracing::info!("no small copy from the server ({e:#}); fetching the picture itself");
            return Box::pin(download(client, source, None)).await;
        }
        Err(e) => return Err(e.into()),
    };
    // A "small copy" that isn't a picture (an error page, an empty body):
    // forgotten, and the picture itself fetched instead.
    if thumbnail && !looks_like_picture(&bytes) && unwrap_multipart(&bytes).is_none_or(|b| !looks_like_picture(&b)) {
        tracing::info!("the server's small copy isn't a picture ({} bytes); fetching the picture itself", bytes.len());
        let _ = client.media().remove_media_content(&req).await;
        return Box::pin(download(client, source, None)).await;
    }
    // Some servers pass on what another server sent them over federation as
    // it came: a multipart/mixed body (a JSON part, then the file). The file
    // is taken out of it, and the copy cached as it came is replaced.
    if let Some(inner) = unwrap_multipart(&bytes) {
        tracing::info!("{}: the server sent the file still wrapped as it came from another server", match source {
            MediaSource::Plain(u) => u.as_str(),
            MediaSource::Encrypted(f) => f.url.as_str(),
        });
        let media = client.media();
        let _ = media.remove_media_content(&req).await;
        return Ok(inner);
    }
    Ok(bytes)
}

/// Whether `bytes` start like a picture file this app can show.
fn looks_like_picture(bytes: &[u8]) -> bool {
    image::guess_format(bytes).is_ok() || crate::avif::is_avif(bytes) || bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml")
}

/// The file in a multipart/mixed body, as servers send media to each other
/// (MSC3916: a JSON part, then the file), when `bytes` is one.
pub fn unwrap_multipart(bytes: &[u8]) -> Option<Vec<u8>> {
    if !bytes.starts_with(b"--") {
        return None;
    }
    let line_end = bytes.windows(2).position(|w| w == b"\r\n")?;
    let boundary = &bytes[2..line_end];
    if boundary.is_empty() || boundary.len() > 200 {
        return None;
    }
    let mut delim = b"\r\n--".to_vec();
    delim.extend_from_slice(boundary);
    let mut rest = &bytes[line_end + 2..];
    let mut found = None;
    loop {
        let end = rest.windows(delim.len()).position(|w| w == delim.as_slice()).unwrap_or(rest.len());
        let part = &rest[..end];
        if let Some(h) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&part[..h]).to_ascii_lowercase();
            let body = &part[h + 4..];
            let json = headers.lines().any(|l| l.starts_with("content-type:") && l.contains("application/json"));
            if !json && headers.lines().any(|l| l.starts_with("content-type:")) {
                found = Some(body.to_vec());
            }
        }
        if end >= rest.len() {
            break;
        }
        rest = &rest[end + delim.len()..];
        if rest.starts_with(b"--") {
            break;
        }
        rest = rest.strip_prefix(b"\r\n").unwrap_or(rest);
    }
    found
}

/// [`download`] of media posted in `room`: if nobody else can give it, it
/// can come from another server in that room (when that's turned on; see
/// [`crate::media_fetch`]).
pub async fn download_in(client: &Client, room: &RoomId, source: &MediaSource, thumb: Option<u32>) -> Result<Vec<u8>> {
    crate::media_fetch::in_room(room.to_owned(), download(client, source, thumb)).await
}

/// A small square thumbnail of an avatar, as encoded image bytes.
pub async fn thumbnail(client: &Client, mxc: &MxcUri, size: u32) -> Result<Vec<u8>> {
    download(client, &MediaSource::Plain(mxc.to_owned()), Some(size)).await
}

/// Sends Markdown text, optionally as a reply.
/// Prefix of the ids we give messages shown before the server has them.
pub const LOCAL_ECHO: &str = "$whisker-local-";

/// Sends a message and returns the id the server gave it.
/// `mentions` are people picked from @-suggestions: (name as typed, user).
/// Their names become links in the formatted text (pills in other apps)
/// while the plain text keeps just the names, and they're listed so they
/// get notified.
pub async fn send_text(room: &Room, text: &str, reply_to: Option<&EventId>, mentions: &[(String, OwnedUserId)]) -> Result<OwnedEventId> {
    let (linked, users) = link_mentions(text, mentions);
    let mut content = text_content(&linked, text);
    if !users.is_empty() {
        content = content.add_mentions(matrix_sdk::ruma::events::Mentions::with_user_ids(users));
    }
    let content = match reply_to {
        Some(id) => room
            .make_reply_event(content, Reply { event_id: id.to_owned(), enforce_thread: EnforceThread::MaybeThreaded, add_mentions: AddMentions::Yes })
            .await
            .map_err(|e| anyhow!("couldn't build the reply: {e}"))?,
        None => content.with_relation(None),
    };
    let started = std::time::Instant::now();
    // The SDK retries failed requests forever by default; give up instead,
    // so the message isn't stuck at "Sending…" (retries reuse the
    // transaction id, so they can't post it twice).
    let config = send_config();
    // A connection that breaks while the server answers ("error decoding
    // response body") is tried again a few times. The transaction id stays
    // the same, so the server posts it once however many tries reach it.
    let txn = matrix_sdk::ruma::TransactionId::new();
    let mut tries = 0;
    let sent = loop {
        match crate::secure::send_content(room, content.clone(), Some(&txn), Some(config)).await {
            Ok(sent) => break sent,
            Err(e) if tries < 3 && e.downcast_ref::<matrix_sdk::Error>().is_some_and(is_network_error) => {
                tries += 1;
                tracing::debug!("sending broke off ({e}); trying again");
                tokio::time::sleep(std::time::Duration::from_secs(2 * tries)).await;
            }
            Err(e) => {
                return Err(match e.downcast::<matrix_sdk::Error>() {
                    Ok(e) => network_error(e),
                    Err(e) => e,
                });
            }
        }
    };
    tracing::debug!(room = %room.room_id(), ms = started.elapsed().as_millis() as u64, "message sent (incl. encryption setup)");
    Ok(sent)
}

/// How messages are sent: given time for a slow server or connection
/// (the SDK's own 30 seconds cut answers off halfway: "error decoding
/// response body"), and given up on in the end instead of retried forever
/// (so a message isn't stuck at "Sending…").
/// Type of the hidden events Whisker sends: one other apps don't know, so
/// they show nothing (encrypted like any message in an encrypted room).
pub const HIDDEN_TYPE: &str = "org.whisker.hidden";

/// Sends `text` as a hidden event: only apps that show hidden events see it.
/// `media`: an uploaded file it carries (as a picture message would, `text`
/// its caption). `thread`: the thread it's in (root, latest message there).
pub async fn send_hidden(room: &Room, text: &str, media: Option<MessageType>, thread: Option<(&EventId, &EventId)>) -> Result<OwnedEventId> {
    let mut content = hidden_content(text, media)?;
    if let Some((root, latest)) = thread {
        content["m.relates_to"] = serde_json::json!({
            "rel_type": "m.thread",
            "event_id": root,
            "is_falling_back": true,
            "m.in_reply_to": { "event_id": latest },
        });
    }
    crate::secure::send(room, HIDDEN_TYPE, content, None, Some(send_config())).await
}

/// A hidden event's content: `{"body": text}`, or a file message's fields.
fn hidden_content(text: &str, media: Option<MessageType>) -> Result<serde_json::Value> {
    Ok(match media {
        Some(m) => serde_json::to_value(RoomMessageEventContent::new(crate::upload::with_caption(m, text)))?,
        None => serde_json::json!({ "body": text }),
    })
}

/// What a hidden event carries beyond text: its file, if it has one (with
/// the caption or the stand-in text), and the thread it's in.
fn hidden_parts(content: &serde_json::Value) -> (Option<(String, Media)>, Option<OwnedEventId>) {
    let thread = content
        .get("m.relates_to")
        .filter(|r| r.get("rel_type").and_then(|t| t.as_str()) == Some("m.thread"))
        .and_then(|r| r.get("event_id")?.as_str())
        .and_then(|id| OwnedEventId::try_from(id).ok());
    let media = content
        .get("msgtype")
        .and_then(|_| {
            let mut c = content.clone();
            // Parsed as a plain message: the thread is read above.
            c.as_object_mut()?.remove("m.relates_to");
            serde_json::from_value::<RoomMessageEventContent>(c).ok()
        })
        .and_then(|c| match parse(&c) {
            Parsed::New { body, media: Some(m), .. } => Some((body, m)),
            _ => None,
        });
    (media, thread)
}

pub fn send_config() -> matrix_sdk::config::RequestConfig {
    matrix_sdk::config::RequestConfig::default().timeout(std::time::Duration::from_secs(90)).retry_limit(3).max_retry_time(std::time::Duration::from_secs(60))
}

/// Whether sending failed on the way (the connection), not by the server
/// saying no.
fn is_network_error(e: &matrix_sdk::Error) -> bool {
    matches!(e, matrix_sdk::Error::Http(h) if matches!(**h, matrix_sdk::HttpError::Reqwest(_)))
}

/// A connection failure in words people can act on.
fn network_error(e: matrix_sdk::Error) -> anyhow::Error {
    if is_network_error(&e) {
        anyhow!("the connection to the server broke off ({e}); check the connection and send it again")
    } else {
        e.into()
    }
}

/// `text` with the first use of each mentioned name made a Markdown link to
/// that person, and the people still mentioned.
pub fn link_mentions(text: &str, picked: &[(String, OwnedUserId)]) -> (String, Vec<OwnedUserId>) {
    let mut out = text.to_owned();
    let mut users = Vec::new();
    for (name, user) in picked {
        if users.contains(user) {
            continue;
        }
        if let Some(i) = out.find(name.as_str()) {
            let link = format!("[{}](https://matrix.to/#/{user})", name.replace(['[', ']'], ""));
            out.replace_range(i..i + name.len(), &link);
            users.push(user.clone());
        }
    }
    (out, users)
}

/// Mentions in a formatted message: (shown name, user id) for each of its
/// links to users (`https://matrix.to/#/@…` or `matrix:u/…`).
/// A message's mentions ([`mention_names`]) and custom emoji ([`emoticons`]).
fn pills_of(html: &str) -> Vec<(String, String)> {
    let mut out = mention_names(html);
    out.extend(emoticons(html));
    out
}

/// The custom emoji in a message's formatted text: the inline pictures
/// other apps send for `:name:` (`<img data-mx-emoticon src="mxc://…"
/// alt=":name:">`), as (`:name:` as the plain text has it, picture address).
/// One per name.
pub fn emoticons(html: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut rest = html;
    while let Some(a) = rest.find("<img") {
        rest = &rest[a + 4..];
        let tag = &rest[..rest.find('>').unwrap_or(rest.len())];
        if !tag.contains("data-mx-emoticon") {
            continue;
        }
        let attr = |name: &str| -> Option<String> {
            let at = tag.find(&format!("{name}="))? + name.len() + 1;
            let v = &tag[at..];
            let (q, v) = match v.chars().next()? {
                c @ ('"' | '\'') => (c, &v[1..]),
                _ => (' ', v),
            };
            let v = &v[..v.find(q).unwrap_or(v.len())];
            Some(v.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'"))
        };
        let Some(src) = attr("src").filter(|s| s.starts_with("mxc://")) else { continue };
        let Some(alt) = attr("alt").or_else(|| attr("title")).map(|a| a.trim().to_owned()).filter(|a| !a.is_empty()) else { continue };
        if !out.iter().any(|(n, _)| *n == alt) {
            out.push((alt, src));
        }
    }
    out
}

pub fn mention_names(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(a) = rest.find("<a ") {
        rest = &rest[a..];
        let Some(close) = rest.find('>') else { break };
        let tag = &rest[..close];
        let user = link_user(tag);
        let body = &rest[close + 1..];
        let Some(end) = body.find("</a>") else { break };
        if let Some(user) = user {
            let name = body[..end].replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'");
            let name = name.trim().to_owned();
            if !name.is_empty() && !out.iter().any(|(n, _)| *n == name) {
                out.push((name, user));
            }
        }
        rest = &body[end..];
    }
    out
}

/// The user an `<a href=…>` tag links to, if it's a user link.
fn link_user(tag: &str) -> Option<String> {
    let href = tag.split("href=").nth(1)?;
    let href = href.trim_start_matches(['"', '\'']);
    let href = &href[..href.find(['"', '\'', ' ']).unwrap_or(href.len())];
    let id = if let Some(rest) = href.split("matrix.to/#/").nth(1) {
        rest.split(['?', '/']).next()?.replace("%40", "@").replace("%3A", ":").replace("%3a", ":")
    } else {
        format!("@{}", href.strip_prefix("matrix:u/")?.split('?').next()?)
    };
    // A real user id only: a pill's text is free, so its target must be checked.
    matrix_sdk::ruma::UserId::parse(&id).is_ok().then_some(id)
}

/// `name` without characters that make text read differently than it
/// is: right-to-left overrides and isolates (`photo\u{202E}gnp.exe` shows as
/// `photoexe.png`), zero-width ones, and control characters.
pub fn plain_name(name: &str) -> String {
    name.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(*c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{061C}')
        })
        .collect()
}

/// A text message: `formatted` (Markdown, with mention links) becomes its
/// formatted text, with bare web addresses made into links there, so every
/// app shows them as links; `plain` is its plain text, as typed.
fn text_content(formatted: &str, plain: &str) -> RoomMessageEventContentWithoutRelation {
    let mut content = RoomMessageEventContentWithoutRelation::text_markdown(autolink(formatted));
    if let MessageType::Text(t) = &mut content.msgtype {
        t.body = plain.to_owned();
        // Your custom emoji (`:name:`) as inline pictures; the plain text
        // keeps `:name:` for apps that only show text.
        let emoji = CUSTOM_EMOJI.read().unwrap().clone();
        let html = t.formatted.as_ref().map_or_else(|| crate::stickers::plain_html(&t.body), |f| f.body.clone());
        if let Some(html) = crate::stickers::inline_emoji(&html, &emoji) {
            t.formatted = Some(matrix_sdk::ruma::events::room::message::FormattedBody::html(html));
        }
    }
    content
}

/// Your custom emoji, (name, plain mxc address), used by messages sent from
/// here: see [`set_custom_emoji`].
static CUSTOM_EMOJI: std::sync::RwLock<Vec<(String, String)>> = std::sync::RwLock::new(Vec::new());

/// The custom emoji (name, plain mxc address) that `:name:` turns into in
/// messages sent, and that reactions with that picture are named by.
pub fn set_custom_emoji(list: Vec<(String, String)>) {
    *CUSTOM_EMOJI.write().unwrap() = list;
}

/// Bare `http(s)://` addresses as Markdown autolinks (`<…>`), so the
/// formatted text has them as links. Left alone: text with code in it
/// (an address there is code), and addresses already in a Markdown link.
fn autolink(text: &str) -> String {
    if text.contains('`') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while !rest.is_empty() {
        let start = rest.find(|c: char| !c.is_whitespace()).unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..end];
        if word.starts_with("https://") || word.starts_with("http://") {
            // Sentence punctuation after it isn't part of the address.
            let url = word.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '\'', '"']);
            let ok = url.len() > "https://".len() && !url.contains(['<', '>']);
            if ok {
                out.push('<');
                out.push_str(url);
                out.push('>');
                out.push_str(&word[url.len()..]);
            } else {
                out.push_str(word);
            }
        } else {
            out.push_str(word);
        }
        rest = &rest[end..];
    }
    out
}

/// Posts `text` as a reply in the thread started by `root`; `latest` is
/// the thread's newest message (for clients without thread support).
pub async fn send_in_thread(room: &Room, root: &EventId, latest: &EventId, text: &str) -> Result<OwnedEventId> {
    use matrix_sdk::ruma::events::relation::Thread;
    let mut content: RoomMessageEventContent = text_content(text, text).into();
    content.relates_to = Some(Relation::Thread(Thread::plain(root.to_owned(), latest.to_owned())));
    crate::secure::send_content(room, content, None, Some(send_config())).await
}

/// Replaces the text of one of our own messages.
pub async fn edit_text(room: &Room, target: &EventId, text: &str) -> Result<()> {
    let new = text_content(text, text);
    if crate::secure::known_kind(room).await.is_ok_and(|k| k.pq) {
        // The SDK can't read the sealed message to check it: made here.
        check_own_message(room, target).await?;
        return send_replacement(room, target, serde_json::to_value(&new)?).await;
    }
    let content = room.make_edit_event(target, EditedContent::RoomMessage(new)).await.map_err(|e| anyhow!("couldn't edit: {e}"))?;
    crate::secure::send_content(room, content, None, Some(send_config())).await?;
    Ok(())
}

/// Changes the caption of a picture, video or file you sent (an empty
/// caption removes it). The file stays as it is.
pub async fn edit_caption(room: &Room, target: &EventId, caption: &str) -> Result<()> {
    use matrix_sdk::ruma::events::room::message::FormattedBody;
    let caption = caption.trim();
    if crate::secure::known_kind(room).await.is_ok_and(|k| k.pq) {
        let mut new = check_own_message(room, target).await?;
        let Some(obj) = new.as_object_mut() else { bail!("couldn't edit: that message doesn't read") };
        obj.remove("m.relates_to");
        obj.remove("m.new_content");
        obj.remove("m.mentions");
        // The file's name stays; the caption is the body beside it.
        let name = obj.get("filename").or_else(|| obj.get("body")).and_then(|v| v.as_str()).unwrap_or("file").to_owned();
        obj.remove("format");
        obj.remove("formatted_body");
        if caption.is_empty() {
            obj.insert("body".into(), name.into());
            obj.remove("filename");
        } else {
            obj.insert("body".into(), caption.into());
            obj.insert("filename".into(), name.into());
            if let Some(f) = FormattedBody::markdown(caption) {
                obj.insert("format".into(), "org.matrix.custom.html".into());
                obj.insert("formatted_body".into(), f.body.into());
            }
        }
        return send_replacement(room, target, new).await;
    }
    let edit = EditedContent::MediaCaption {
        caption: (!caption.is_empty()).then(|| caption.to_owned()),
        formatted_caption: FormattedBody::markdown(caption),
        mentions: None,
    };
    let content = room.make_edit_event(target, edit).await.map_err(|e| anyhow!("couldn't edit: {e}"))?;
    crate::secure::send_content(room, content, None, Some(send_config())).await?;
    Ok(())
}

/// The content of one of our own messages, read through a secure room's
/// seal (for an edit, which only its sender may make).
async fn check_own_message(room: &Room, target: &EventId) -> Result<serde_json::Value> {
    let ev = room.event(target, None).await.map_err(|e| anyhow!("couldn't edit: {e}"))?;
    let raw = crate::secure::opened(room, &ev).await.map_err(|e| anyhow!("couldn't edit: {e:#}"))?;
    let v: serde_json::Value = serde_json::from_str(raw.json().get())?;
    if v["sender"].as_str() != Some(room.own_user_id().as_str()) {
        bail!("couldn't edit: only your own messages can be changed");
    }
    if v["type"] != "m.room.message" {
        bail!("couldn't edit: that isn't a message");
    }
    Ok(v["content"].clone())
}

/// Sends `new` (a message's content) as the replacement of `target`.
async fn send_replacement(room: &Room, target: &EventId, new: serde_json::Value) -> Result<()> {
    let mut content = new.clone();
    if let Some(body) = new["body"].as_str() {
        content["body"] = format!("* {body}").into();
    }
    if let Some(f) = new["formatted_body"].as_str() {
        content["formatted_body"] = format!("* {f}").into();
    }
    content["m.new_content"] = new;
    content["m.relates_to"] = serde_json::json!({ "rel_type": "m.replace", "event_id": target });
    crate::secure::send(room, "m.room.message", content, None, Some(send_config())).await?;
    Ok(())
}

/// Reacts to a message with `key` (an emoji). Returns the reaction's id.
pub async fn react(room: &Room, target: &EventId, key: &str) -> Result<OwnedEventId> {
    use matrix_sdk::ruma::events::reaction::ReactionEventContent;
    use matrix_sdk::ruma::events::relation::Annotation;
    // A custom emoji: its picture, named the way other apps (Cinny) read it.
    if key.starts_with("mxc://") {
        let name = CUSTOM_EMOJI.read().unwrap().iter().find(|(_, m)| m == key).map(|(n, _)| format!(":{n}:"));
        let mut content = serde_json::json!({ "m.relates_to": { "rel_type": "m.annotation", "event_id": target, "key": key } });
        if let Some(n) = name {
            content["shortcode"] = n.into();
        }
        return crate::secure::send(room, "m.reaction", content, None, Some(send_config())).await;
    }
    let content = ReactionEventContent::new(Annotation::new(target.to_owned(), key.to_owned()));
    crate::secure::send_content(room, content, None, Some(send_config())).await
}

/// Posts a copy of a message from `from` into `to`. A plain file is
/// re-posted as the same file (no download or upload); an encrypted one as
/// a fresh copy with its own key (see [`crate::files::copy_encrypted`]).
/// Replies and mentions are dropped, and an edited message goes as its
/// newest text.
pub async fn forward(
    from: &Room,
    event_id: &EventId,
    to: &Room,
    edited_body: Option<&str>,
    opts: &crate::upload::UploadOptions,
    as_is: bool,
) -> Result<OwnedEventId> {
    let content = match edited_body {
        Some(body) => RoomMessageEventContent::text_plain(body),
        None => {
            let ev = from.event(event_id, None).await.context("couldn't fetch that message")?;
            let raw = crate::secure::opened(from, &ev).await?;
            let mut content = match raw.deserialize().context("couldn't read that message")? {
                AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(m))) => m.content,
                AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomEncrypted(_)) => {
                    bail!("this message can't be forwarded: this device doesn't have its key")
                }
                _ => bail!("only messages can be forwarded"),
            };
            let reply = matches!(content.relates_to, Some(Relation::Reply { .. }));
            content.relates_to = None;
            content.mentions = None;
            // A reply carries a quote of what it answers; send just its own text.
            if let (true, MessageType::Text(t)) = (reply, &content.msgtype) {
                content = RoomMessageEventContent::text_plain(strip_reply_fallback(&t.body));
            }
            if crate::files::has_encrypted_media(&content.msgtype) {
                // Its key goes with it: never into a room anyone can read.
                crate::files::must_be_encrypted(to).await?;
                // As it is (the same file and key, at once) only when asked
                // for; else a fresh copy with a key of its own.
                if !as_is {
                    let msg = crate::files::copy_encrypted(from, &content.msgtype, to, opts).await?;
                    return crate::upload::post(to, msg).await;
                }
            }
            content
        }
    };
    crate::secure::send_content(to, content, None, Some(send_config())).await
}

/// Deletes (redacts) up to `limit` of a room's newest messages, reactions
/// and the like, newest first (`None`: all of them). Room events (joins,
/// names…) and what's already deleted stay. `progress` hears the count so
/// far. Returns (deleted, failed).
///
/// With `only`, just that person's messages are deleted and counted (what
/// someone who can't delete others' messages clears: their own).
/// Messages in `keep` (bookmarked ones) stay, and don't count.
pub async fn clear_room(room: &Room, limit: Option<usize>, only: Option<&UserId>, keep: &std::collections::HashSet<String>, progress: impl Fn(usize)) -> Result<(usize, usize)> {
    let limit = limit.unwrap_or(usize::MAX);
    let (mut done, mut failed) = (0usize, 0usize);
    let mut from: Option<String> = None;
    // Pages in a row with nothing in them (a server that filters by sender
    // after cutting the page can send some before the room's start).
    let mut empty = 0;
    loop {
        let mut opts = MessagesOptions::backward();
        opts.limit = UInt::from(100u32);
        opts.from = from.clone();
        if let Some(who) = only {
            // The server skips everyone else's, so a long room goes quickly.
            opts.filter.senders = Some(vec![who.to_owned()]);
        }
        let page = room.messages(opts).await?;
        for ev in &page.chunk {
            if done + failed >= limit {
                return Ok((done, failed));
            }
            let raw = ev.raw();
            let kind = raw.get_field::<String>("type").ok().flatten().unwrap_or_default();
            let is_state = raw.get_field::<serde_json::Value>("state_key").ok().flatten().is_some();
            let gone = raw.get_field::<serde_json::Value>("unsigned").ok().flatten().is_some_and(|u| u.get("redacted_because").is_some());
            if is_state || gone || kind == "m.room.redaction" {
                continue;
            }
            if let Some(who) = only
                && raw.get_field::<OwnedUserId>("sender").ok().flatten().as_deref() != Some(who)
            {
                continue;
            }
            let Some(id) = ev.event_id() else { continue };
            if keep.contains(id.as_str()) {
                continue;
            }
            // Our own files go from the server too (anoncat).
            let files = crate::anoncat::files_of(room, ev).await;
            match room.redact(id, None, None).await {
                Ok(_) => {
                    crate::anoncat::delete_files(&room.client(), &files).await;
                    done += 1;
                    progress(done);
                }
                Err(e) => {
                    tracing::warn!("couldn't delete {id}: {e}");
                    failed += 1;
                }
            }
            // Gentle on the server's rate limits.
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        empty = if page.chunk.is_empty() { empty + 1 } else { 0 };
        let patience = if only.is_some() { 10 } else { 1 };
        match page.end {
            Some(end) if empty < patience && from.as_ref() != Some(&end) => from = Some(end),
            _ => return Ok((done, failed)),
        }
    }
}

/// The biggest upload `room`'s server takes: its word is final. When it
/// doesn't say, nothing is refused here (the server refuses what it won't
/// take). Big files are sent from disk (see [`FROM_DISK`]), not memory.
async fn upload_limit(room: &Room) -> u64 {
    match room.client().load_or_fetch_max_upload_size().await {
        Ok(n) => u64::from(n),
        Err(_) => u64::MAX,
    }
}

fn too_big(limit: u64) -> anyhow::Error {
    anyhow::anyhow!("that file is over {} MB, the most this server takes", limit / 1_048_576)
}

/// Files bigger than this (that aren't pictures) are sent straight from
/// disk instead of being read into memory first.
const FROM_DISK: u64 = 64 * 1024 * 1024;

/// Whether the file at `path` starts the way a picture Whisker cleans does.
async fn starts_as_picture(path: &Path) -> bool {
    use tokio::io::AsyncReadExt;
    let mut head = vec![0u8; 64];
    let Ok(mut f) = tokio::fs::File::open(path).await else { return false };
    let n = f.read(&mut head).await.unwrap_or(0);
    crate::upload::is_picture(&head[..n])
}

/// Uploads a file from disk (prepared as `opts` say: see [`crate::upload`])
/// and returns the message to post with [`crate::upload::post`]; calls
/// `progress` with the percentage sent as it goes.
pub async fn upload_file(
    room: &Room,
    path: &Path,
    opts: &crate::upload::UploadOptions,
    progress: impl Fn(u8) + Send + 'static,
) -> Result<MessageType> {
    // Picked from another app on Android: only in memory (see memfiles).
    if let Some(data) = crate::memfiles::get(path) {
        let limit = upload_limit(room).await;
        if data.len() as u64 > limit {
            return Err(too_big(limit));
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        return upload_bytes(room, &name, data.to_vec(), None, opts, progress).await;
    }
    let meta = tokio::fs::metadata(path)
        .await
        .context("can't read that file")?;
    let limit = upload_limit(room).await;
    if meta.len() > limit {
        return Err(too_big(limit));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    if meta.len() > FROM_DISK && !starts_as_picture(path).await {
        let (path, opts2, name2) = (path.to_owned(), opts.clone(), name.clone());
        let prepared = tokio::task::spawn_blocking(move || {
            let is_video = mime_guess::from_path(&path).first().is_some_and(|m| m.type_() == mime_guess::mime::VIDEO);
            let poster = is_video.then(|| video_poster(&path)).flatten();
            crate::upload::prepare_file(&path, &name2, &opts2, poster)
        })
        .await?;
        if let Some(why) = &prepared.unclean {
            bail!("not sent: {why}. To send it as it is, turn off \"Remove metadata\" in Settings → Uploads");
        }
        return crate::upload::upload(room, prepared, opts.always_encrypt, progress).await;
    }
    let data = tokio::fs::read(path).await?;
    upload_bytes(room, &name, data, Some(path.to_owned()), opts, progress).await
}

/// Uploads a file from disk and posts it (as an image when it is one).
pub async fn send_file(
    room: &Room,
    path: &Path,
    opts: &crate::upload::UploadOptions,
    progress: impl Fn(u8) + Send + 'static,
) -> Result<()> {
    let message = upload_file(room, path, opts, progress).await?;
    crate::upload::post(room, message).await.map(drop)
}

/// `path`: where the file is on disk, for a video's preview frame.
async fn upload_bytes(
    room: &Room,
    name: &str,
    data: Vec<u8>,
    path: Option<std::path::PathBuf>,
    opts: &crate::upload::UploadOptions,
    progress: impl Fn(u8) + Send + 'static,
) -> Result<MessageType> {
    let (name, opts2) = (name.to_owned(), opts.clone());
    let prepared = tokio::task::spawn_blocking(move || {
        // A poster frame, so a video shows as a picture rather than a file.
        let is_video = |p: &Path| mime_guess::from_path(p).first().is_some_and(|m| m.type_() == mime_guess::mime::VIDEO);
        let poster = match path {
            Some(p) => Some(p).filter(|p| is_video(p)).and_then(|p| video_poster(&p)),
            // Only bytes (shared from another app): read from memory.
            None if is_video(Path::new(&name)) => {
                let ext = Path::new(&name).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
                poster_from_memory(&data, ext.as_deref())
            }
            None => None,
        };
        crate::upload::prepare(&name, data, &opts2, poster)
    })
    .await?;
    if let Some(why) = &prepared.unclean {
        bail!("not sent: {why}. To send it as it is, turn off \"Remove metadata\" in Settings → Uploads");
    }
    let limit = upload_limit(room).await;
    if prepared.data.len() as u64 > limit {
        return Err(too_big(limit));
    }
    crate::upload::upload(room, prepared, opts.always_encrypt, progress).await
}

/// A still from a video, made by ffmpeg (when it's installed) or the
/// phone's own decoder.
pub struct Poster {
    pub jpeg: Vec<u8>,
    /// The still's width and height.
    pub size: (u32, u32),
    /// The video's.
    pub video_size: (u32, u32),
    pub duration: Option<std::time::Duration>,
}

/// Widest poster frame made.
const POSTER_PX: u32 = 640;

/// What ffprobe says about a video file.
#[derive(Clone, Copy, Debug)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration: Option<std::time::Duration>,
    /// It has a sound track.
    pub audio: bool,
    /// Its first subtitle track, if it has one.
    pub subtitles: Option<Subtitles>,
}

/// What kind of subtitles a video carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subtitles {
    /// Text (SRT, ASS, WebVTT, MP4 text), drawn with a font.
    Text,
    /// Pictures (Blu-ray PGS, DVD, DVB), laid over the video.
    Bitmap,
}

/// One of a video's subtitle tracks that can be drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// Which of the file's subtitle tracks it is, as ffmpeg counts them
    /// (0 is the first; ones that can't be drawn are counted too).
    pub index: usize,
    pub kind: Subtitles,
    /// Its language and title as the file gives them, else "Track 2".
    pub label: String,
}

/// The subtitle tracks in ffprobe's lines: each stream lists its codec,
/// its type, then its tags.
fn subtitle_tracks(text: &str) -> Vec<SubtitleTrack> {
    let mut tracks = Vec::new();
    let mut count = 0;
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    for (i, line) in lines.iter().enumerate() {
        let Some(codec) = line.strip_prefix("codec_name=") else { continue };
        if lines.get(i + 1) != Some(&"codec_type=subtitle") {
            continue;
        }
        let index = count;
        count += 1;
        let Some(kind) = subtitle_kind(codec) else { continue };
        // This stream's tags: up to the next stream.
        let tags = lines[i + 1..].iter().take_while(|l| !l.starts_with("codec_name="));
        let tag = |name: &str| tags.clone().find_map(|l| l.strip_prefix(name)?.strip_prefix('=')).map(str::trim).filter(|v| !v.is_empty() && *v != "und");
        let label = match (tag("TAG:language"), tag("TAG:title")) {
            (Some(language), Some(title)) if !title.eq_ignore_ascii_case(language) => format!("{language} · {title}"),
            (Some(one), _) | (None, Some(one)) => one.to_owned(),
            (None, None) => format!("Track {}", index + 1),
        };
        // No control characters, and not too long for the menu.
        let label: String = label.chars().filter(|c| !c.is_control()).take(40).collect();
        tracks.push(SubtitleTrack { index, kind, label });
    }
    tracks
}

fn subtitle_kind(codec: &str) -> Option<Subtitles> {
    match codec {
        "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text" | "microdvd" => Some(Subtitles::Text),
        "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub" => Some(Subtitles::Bitmap),
        _ => None,
    }
}

/// Demuxers ffmpeg and ffprobe may use on media someone sent: real audio and
/// video containers only. Playlists (HLS, DASH), concat lists, SDP and the
/// like are left out: they make ffmpeg open other addresses itself, past
/// the account's proxy (to the sender's server, or this device's network).
pub const SAFE_FORMATS: &str = "mov,mp4,m4a,3gp,matroska,webm,avi,mpegts,ogg,mp3,flac,wav,aac,amr,flv,asf,mpeg";

/// Input options that hold ffmpeg to `input` itself: through the relay
/// (an `http://127.0.0.1` address) only http over tcp, else only local
/// files, and only [`SAFE_FORMATS`]. Goes before `-i`.
/// Whether ffmpeg can be run here.
pub fn ffmpeg_available() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        crate::tool("ffmpeg")
            .arg("-version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

pub fn ffmpeg_guard(input: &std::ffi::OsStr) -> [&'static str; 4] {
    let remote = input.to_string_lossy().starts_with("http://");
    ["-protocol_whitelist", if remote { "http,tcp" } else { "file" }, "-format_whitelist", SAFE_FORMATS]
}

/// What kind of audio or video `bytes` really are, by their first bytes,
/// as a file extension. `None` for anything else, whatever the sender
/// called it: such a file is never handed to a player or the system.
pub fn sniff_media(bytes: &[u8]) -> Option<&'static str> {
    let at = |i: usize, m: &[u8]| bytes.get(i..i + m.len()) == Some(m);
    if at(4, b"ftyp") {
        return Some(if at(8, b"M4A ") || at(8, b"M4B ") { "m4a" } else if at(8, b"qt  ") { "mov" } else { "mp4" });
    }
    if at(0, &[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some(if bytes.len() > 64 && bytes[..64].windows(4).any(|w| w == b"webm") { "webm" } else { "mkv" });
    }
    if at(0, b"OggS") {
        return Some("ogg");
    }
    if at(0, b"fLaC") {
        return Some("flac");
    }
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some("wav");
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some("avi");
    }
    if at(0, b"#!AMR") {
        return Some("amr");
    }
    if at(0, b"ID3") {
        return Some("mp3");
    }
    if bytes.len() > 376 && bytes[0] == 0x47 && bytes[188] == 0x47 && bytes[376] == 0x47 {
        return Some("ts");
    }
    if bytes.len() > 1 && bytes[0] == 0xff {
        return match bytes[1] & 0xf6 {
            0xf0 => Some("aac"),
            _ if bytes[1] & 0xe0 == 0xe0 => Some("mp3"),
            _ => None,
        };
    }
    None
}

/// Size, length, sound and subtitles, via ffprobe (when installed). `input`
/// is a file, or an address ffprobe can read.
pub fn probe_video(input: impl AsRef<std::ffi::OsStr>) -> Option<VideoInfo> {
    parse_probe(&probe_text(input.as_ref())?)
}

/// Like [`probe_video`], but sound alone (a voice message, a song) does too:
/// then the width and height are 0.
pub fn probe_media(input: impl AsRef<std::ffi::OsStr>) -> Option<VideoInfo> {
    probe_media_tracks(input).map(|(info, _)| info)
}

/// [`probe_media`], and the subtitle tracks to choose from.
pub fn probe_media_tracks(input: impl AsRef<std::ffi::OsStr>) -> Option<(VideoInfo, Vec<SubtitleTrack>)> {
    let text = probe_text(input.as_ref())?;
    let info = parse_probe(&text).or_else(|| parse_sound(&text))?;
    Some((info, subtitle_tracks(&text)))
}

/// A file with only sound, from ffprobe's lines.
fn parse_sound(text: &str) -> Option<VideoInfo> {
    if !text.lines().any(|l| l.trim() == "codec_type=audio") {
        return None;
    }
    Some(VideoInfo { width: 0, height: 0, duration: probed_length(text), audio: true, subtitles: None })
}

/// How long a file runs, from ffprobe's lines: the file's or a stream's
/// length, else a stream's DURATION tag ("00:03:21.000000000"), which is
/// all WebM and MKV files made a piece at a time (YouTube's) have.
fn probed_length(text: &str) -> Option<std::time::Duration> {
    let secs = |v: &str| v.parse::<f64>().ok().filter(|d| d.is_finite() && *d > 0.0);
    let clock = |v: &str| {
        let mut parts = v.split(':').rev();
        let s = secs(parts.next()?).unwrap_or(0.0);
        let m = parts.next().map_or(Some(0.0), |p| p.parse::<f64>().ok())?;
        let h = parts.next().map_or(Some(0.0), |p| p.parse::<f64>().ok())?;
        Some(h * 3600.0 + m * 60.0 + s).filter(|d| *d > 0.0)
    };
    let lines = || text.lines().map(str::trim);
    lines()
        .filter_map(|l| l.strip_prefix("duration=").and_then(secs))
        .reduce(f64::max)
        .or_else(|| lines().filter_map(|l| l.strip_prefix("TAG:DURATION=").and_then(clock)).reduce(f64::max))
        .map(std::time::Duration::from_secs_f64)
}

fn probe_text(input: &std::ffi::OsStr) -> Option<String> {
    use std::process::Stdio;
    let probe = crate::tool("ffprobe")
        .args(ffmpeg_guard(input.as_ref()))
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name,width,height,duration:stream_side_data=rotation:stream_tags=rotate,language,title,DURATION:format=duration", "-of", "default=nw=1"])
        .arg(input)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&probe.stdout).into_owned())
}

/// Reads ffprobe's `key=value` lines. The size is the one the video is
/// shown at: phones film upright videos sideways and mark them "turn 90°",
/// which players (ffmpeg too) do, so width and height swap.
fn parse_probe(text: &str) -> Option<VideoInfo> {
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=').map(str::trim).filter(|v| *v != "N/A"));
    let width: u32 = field("width")?.parse().ok()?;
    let height: u32 = field("height")?.parse().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let turned = field("rotation").or_else(|| field("TAG:rotate")).and_then(|r| r.parse::<f64>().ok()).is_some_and(|r| (r.round() as i64).rem_euclid(180) == 90);
    let (width, height) = if turned { (height, width) } else { (width, height) };
    let duration = probed_length(text);
    let audio = text.lines().any(|l| l.trim() == "codec_type=audio");
    // Each stream lists its codec, then its type.
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let subtitles = lines.windows(2).find_map(|w| match (w[0].strip_prefix("codec_name="), w[1]) {
        (Some(codec), "codec_type=subtitle") => subtitle_kind(codec),
        _ => None,
    });
    Some(VideoInfo { width, height, duration, audio, subtitles })
}

/// A frame from early in the video at `path` (a file, or an address
/// ffmpeg can read), as a JPEG.
pub fn video_poster(path: impl AsRef<std::ffi::OsStr>) -> Option<Poster> {
    use std::process::Stdio;
    let path = path.as_ref();
    // Phones: their own decoder makes it.
    if let Some(tools) = crate::upload::media_tools() {
        return (tools.poster)(path);
    }
    let VideoInfo { width: w, height: h, duration, .. } = probe_video(path)?;
    let pw = w.min(POSTER_PX) & !1;
    let ph = ((u64::from(h) * u64::from(pw) / u64::from(w)) as u32).max(2) & !1;
    // A second in skips black fade-ins; short clips use their first frame.
    for seek in ["1", "0"] {
        let out = crate::tool("ffmpeg")
            .args(["-v", "error", "-nostdin"])
            .args(ffmpeg_guard(path))
            .args(["-ss", seek, "-i"])
            .arg(path)
            // No encoder name or other tags in the picture that gets sent.
            .args(["-frames:v", "1", "-vf", &format!("scale={pw}:{ph}"), "-map_metadata", "-1", "-fflags", "+bitexact", "-flags:v", "+bitexact", "-f", "image2", "-c:v", "mjpeg", "-q:v", "4", "pipe:1"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.stdout.is_empty() {
            return Some(Poster { jpeg: out.stdout, size: (pw, ph), video_size: (w, h), duration });
        }
    }
    None
}

/// A frame from early in a video held in memory (named `.ext`), as a
/// JPEG. ffmpeg reads it over a private address on this computer (a
/// [`crate::files::Relay`]), so the video is never written out: on Windows
/// Whisker's private folder is on the disk. Phones, whose decoder needs a
/// file, use Whisker's own storage, which other apps can't read. Called
/// off the async threads (it waits for ffmpeg).
pub fn poster_from_memory(data: &[u8], ext: Option<&str>) -> Option<Poster> {
    if crate::upload::media_tools().is_some() {
        let dir = crate::stores::scratch()?;
        let copy = dir.write(&ext.map_or("video".to_owned(), |e| format!("video.{e}")), data).ok()?;
        return video_poster(&copy);
    }
    let rt = tokio::runtime::Handle::try_current().ok()?;
    let relay = rt.block_on(crate::files::Relay::serve(crate::files::RemoteFile::in_memory(data.to_vec()))).ok()?;
    let poster = video_poster(&relay.url);
    drop(relay);
    poster
}

/// Uploads `data` as a file called `name` (its extension sets the type)
/// and posts it.
pub async fn send_bytes(
    room: &Room,
    name: &str,
    data: Vec<u8>,
    opts: &crate::upload::UploadOptions,
) -> Result<()> {
    let limit = upload_limit(room).await;
    if data.len() as u64 > limit {
        return Err(too_big(limit));
    }
    let message = upload_bytes(room, name, data, None, opts, |_| ()).await?;
    crate::upload::post(room, message).await.map(drop)
}

/// Sends a voice message (a recording, in `mime`, `duration` long) the
/// way Element sends them: an audio message marked as voice, with its
/// length and `waveform` (0–1024), so other apps show it as one. It's
/// Whisker's own recording, so there's no metadata to take out.
pub async fn send_voice(
    room: &Room,
    data: Vec<u8>,
    mime: &str,
    ext: &str,
    duration: std::time::Duration,
    waveform: Vec<u16>,
    opts: &crate::upload::UploadOptions,
) -> Result<()> {
    use matrix_sdk::ruma::events::room::message::{UnstableAmplitude, UnstableAudioDetailsContentBlock, UnstableVoiceContentBlock};
    let limit = upload_limit(room).await;
    if data.len() as u64 > limit {
        return Err(too_big(limit));
    }
    let prepared = crate::upload::Prepared {
        name: format!("Voice message.{ext}"),
        mime: mime.parse().unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM),
        data,
        size: None,
        duration: Some(duration),
        thumb: None,
        unclean: None,
        on_disk: None,
    };
    let MessageType::Audio(mut audio) = crate::upload::upload(room, prepared, opts.always_encrypt, |_| ()).await? else {
        bail!("the recording wasn't taken as sound");
    };
    if let Some(info) = audio.info.as_mut() {
        info.duration = Some(duration);
    }
    audio.audio = Some(UnstableAudioDetailsContentBlock::new(duration, waveform.into_iter().map(UnstableAmplitude::new).collect()));
    audio.voice = Some(UnstableVoiceContentBlock::new());
    crate::upload::post(room, MessageType::Audio(audio)).await.map(drop)
}

#[cfg(test)]
mod tests {
    #[test]
    fn takes_the_file_out_of_a_federation_multipart_body() {
        let png = b"\x89PNG\r\n\x1a\nrest of it\r\nwith a line";
        let mut body = b"--abc123\r\nContent-Type: application/json\r\n\r\n{}\r\n--abc123\r\nContent-Type: image/png\r\n\r\n".to_vec();
        body.extend_from_slice(png);
        body.extend_from_slice(b"\r\n--abc123--\r\n");
        assert_eq!(super::unwrap_multipart(&body).as_deref(), Some(&png[..]));
        assert_eq!(super::unwrap_multipart(png), None);
        assert_eq!(super::unwrap_multipart(b"--abc\r\nContent-Type: application/json\r\n\r\n{}\r\n--abc--"), None);
    }

    #[test]
    fn lists_subtitle_tracks_to_pick_from() {
        // As ffprobe prints a video with sound, two text tracks, one that
        // can't be drawn, and a picture track.
        let text = "codec_name=h264\ncodec_type=video\nwidth=1280\nheight=720\ncodec_name=aac\ncodec_type=audio\n\
            codec_name=subrip\ncodec_type=subtitle\nwidth=N/A\nheight=N/A\nTAG:language=eng\nTAG:title=English (full)\n\
            codec_name=subrip\ncodec_type=subtitle\nwidth=N/A\nheight=N/A\nTAG:language=spa\n\
            codec_name=eia_608\ncodec_type=subtitle\nTAG:language=eng\n\
            codec_name=hdmv_pgs_subtitle\ncodec_type=subtitle\nwidth=1920\nheight=1080\nduration=6.189000\n";
        let tracks = super::subtitle_tracks(text);
        let seen: Vec<(usize, super::Subtitles, &str)> = tracks.iter().map(|t| (t.index, t.kind, t.label.as_str())).collect();
        assert_eq!(seen, [(0, super::Subtitles::Text, "eng · English (full)"), (1, super::Subtitles::Text, "spa"), (3, super::Subtitles::Bitmap, "Track 4")]);
        assert!(super::subtitle_tracks("codec_name=h264\ncodec_type=video\nwidth=2\nheight=2\n").is_empty());
    }

    #[test]
    fn a_files_length_from_its_streams_tag() {
        let webm = "codec_name=vp9\ncodec_type=video\nwidth=640\nheight=360\nduration=N/A\nTAG:DURATION=00:03:21.500000000\nduration=N/A\n";
        assert_eq!(super::probed_length(webm), Some(std::time::Duration::from_secs_f64(201.5)));
        assert_eq!(super::probed_length("duration=N/A\nduration=12.5\n"), Some(std::time::Duration::from_secs_f64(12.5)));
        assert_eq!(super::probed_length("duration=N/A\n"), None);
    }

    #[test]
    fn upright_phone_videos_swap_their_size() {
        let probe = |extra: &str| super::parse_probe(&format!("codec_name=h264\ncodec_type=video\nwidth=1920\nheight=1080\n{extra}duration=1.5\n")).unwrap();
        assert_eq!((probe("").width, probe("").height), (1920, 1080));
        assert_eq!((probe("rotation=-90\n").width, probe("rotation=-90\n").height), (1080, 1920));
        assert_eq!((probe("TAG:rotate=270\n").width, probe("TAG:rotate=270\n").height), (1080, 1920));
        assert_eq!((probe("rotation=180\n").width, probe("rotation=180\n").height), (1920, 1080));
    }

    use super::*;

    #[test]
    fn folds_only_in_formatted_text_are_kept() {
        use matrix_sdk::ruma::events::room::message::FormattedBody;
        let f = FormattedBody::html("<p>Hi</p><details><summary>More <b>info</b></summary><ul><li>one</li></ul></details>");
        assert_eq!(with_details("Hi More info one", Some(&f)), "Hi\n<details>\n<summary>More **info**</summary>\n- one\n</details>");
        // Folds already in the text: left as sent.
        assert_eq!(with_details("<details>x</details>", Some(&f)), "<details>x</details>");
    }

    #[test]
    fn custom_emoji_are_found_in_formatted_text() {
        let html = r#"hi <img data-mx-emoticon height="32" src="mxc://ex.org/abc" alt=":custom_gun:" title=":custom_gun:"> and <img src="mxc://ex.org/photo" alt="photo"> <img data-mx-emoticon src='mxc://ex.org/d' alt=':cat:'>"#;
        assert_eq!(
            emoticons(html),
            vec![(":custom_gun:".to_owned(), "mxc://ex.org/abc".to_owned()), (":cat:".to_owned(), "mxc://ex.org/d".to_owned())]
        );
        assert!(emoticons("<img data-mx-emoticon src=\"https://x.org/a.png\" alt=\":a:\">").is_empty());
    }

    #[test]
    fn hidden_events_carry_pictures_and_threads() {
        use matrix_sdk::ruma::events::room::message::ImageMessageEventContent;
        let img = MessageType::Image(ImageMessageEventContent::plain("cat.png".into(), "mxc://h.example/abc".into()));
        let mut c = hidden_content("look", Some(img)).unwrap();
        c["m.relates_to"] = serde_json::json!({"rel_type": "m.thread", "event_id": "$root:h.example", "m.in_reply_to": {"event_id": "$last:h.example"}});
        let (media, thread) = hidden_parts(&c);
        let (caption, media) = media.unwrap();
        assert_eq!(caption, "look");
        assert_eq!(media.name, "cat.png");
        assert_eq!(thread.unwrap().as_str(), "$root:h.example");
        // Text only, outside a thread.
        let (m, t) = hidden_parts(&hidden_content("hi", None).unwrap());
        assert!(m.is_none() && t.is_none());
    }

    #[test]
    fn makes_video_posters() {
        let dir = std::env::temp_dir().join(format!("whisker-poster-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        let made = crate::tool("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=1280x720:rate=10:duration=2", "-pix_fmt", "yuv420p"])
            .arg(&video)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("no ffmpeg; skipping");
            return;
        }
        let p = video_poster(&video).expect("a poster");
        let bytes = std::fs::read(&video).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(&p.jpeg[..2], [0xFF, 0xD8]);
        assert_eq!(p.size, (640, 360));
        assert_eq!(p.video_size, (1280, 720));
        assert!(p.duration.is_some_and(|d| d.as_secs_f64() > 1.5));
        // The same from memory, with nothing written out.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let from_memory = rt.block_on(rt.spawn_blocking(move || poster_from_memory(&bytes, Some("mp4")))).unwrap().expect("a poster from memory");
        assert_eq!((from_memory.size, from_memory.video_size), (p.size, p.video_size));
    }

    #[test]
    fn strips_reply_fallback() {
        assert_eq!(strip_reply_fallback("> <@a:b> hi\n> there\n\nmy answer"), "my answer");
        assert_eq!(strip_reply_fallback("no quote"), "no quote");
    }
}

/// A room listed in a server's public room directory.
#[derive(Debug, Clone)]
pub struct PublicRoom {
    pub room_id: OwnedRoomId,
    pub name: String,
    pub alias: Option<String>,
    pub topic: Option<String>,
    pub members: u64,
    pub avatar: Option<OwnedMxcUri>,
}

/// Searches the public room directory of `server` (or the account's own
/// homeserver). Returns the rooms and a token for the next page.
pub async fn public_rooms(client: &Client, server: Option<&str>, search: &str, since: Option<String>) -> Result<(Vec<PublicRoom>, Option<String>)> {
    use matrix_sdk::ruma::api::client::directory::get_public_rooms_filtered::v3::Request;
    use matrix_sdk::ruma::directory::Filter;
    let mut req = Request::new();
    req.limit = Some(UInt::from(30u32));
    req.since = since;
    if let Some(s) = server.map(str::trim).filter(|s| !s.is_empty()) {
        req.server = Some(s.try_into().map_err(|_| anyhow!("“{s}” isn't a server name like matrix.org"))?);
    }
    let mut filter = Filter::new();
    let q = search.trim();
    if !q.is_empty() {
        filter.generic_search_term = Some(q.to_owned());
    }
    req.filter = filter;
    let resp = client.public_rooms_filtered(req).await?;
    let rooms = resp
        .chunk
        .into_iter()
        .map(|r| PublicRoom {
            name: r
                .name
                .clone()
                .or_else(|| r.canonical_alias.as_ref().map(|a| a.to_string()))
                .unwrap_or_else(|| r.room_id.to_string()),
            alias: r.canonical_alias.map(|a| a.to_string()),
            topic: r.topic,
            members: r.num_joined_members.into(),
            avatar: r.avatar_url,
            room_id: r.room_id,
        })
        .collect();
    Ok((rooms, resp.next_batch))
}

/// Joins a room by id (`!abc:server`) or address (`#name:server`).
pub async fn join(client: &Client, id_or_alias: &str) -> Result<Room> {
    use matrix_sdk::ruma::{OwnedRoomOrAliasId, OwnedServerName};
    let target: OwnedRoomOrAliasId = id_or_alias.trim().try_into().map_err(|_| anyhow!("that isn't a room address like #room:server"))?;
    // Ask the room's own server to help us in, as well as ours.
    let via: Vec<OwnedServerName> = target.server_name().map(ToOwned::to_owned).into_iter().collect();
    let room = join_patiently(client, &target, &via).await?;
    check_room_type(&room).await;
    Ok(room)
}

/// How long a join that timed out is waited for.
const JOIN_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Joins as the SDK does, but waits past the request's time limit. Joining a
/// room on another server can take minutes while ours fetches the room from
/// it, and the join still goes through after the request gave up: then the
/// room turns up as joined in a later sync.
pub async fn join_patiently(client: &Client, target: &matrix_sdk::ruma::RoomOrAliasId, via: &[matrix_sdk::ruma::OwnedServerName]) -> Result<Room> {
    let err = match client.join_room_by_id_or_alias(target, via).await {
        Ok(room) => return Ok(room),
        Err(e) if e.to_string().contains("timed out") => e,
        Err(e) => return Err(e.into()),
    };
    let id = match <&RoomId>::try_from(target) {
        Ok(id) => id.to_owned(),
        Err(alias) => client.resolve_room_alias(alias).await?.room_id,
    };
    tracing::debug!("joining {id} timed out; waiting for the server to finish");
    let started = std::time::Instant::now();
    while started.elapsed() < JOIN_WAIT {
        if let Some(room) = client.get_room(&id).filter(|r| r.state() == matrix_sdk::RoomState::Joined) {
            return Ok(room);
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    Err(anyhow!("{err} (your server may still finish joining; the room shows up if it does)"))
}

#[cfg(test)]
mod media_safety_tests {
    use super::*;

    #[test]
    fn only_real_media_plays() {
        let mut mp4 = vec![0, 0, 0, 0x18];
        mp4.extend_from_slice(b"ftypisom");
        assert_eq!(sniff_media(&mp4), Some("mp4"));
        assert_eq!(sniff_media(b"OggS\0\x02"), Some("ogg"));
        assert_eq!(sniff_media(b"ID3\x04\0"), Some("mp3"));
        // A program, a playlist or a web page, whatever it's called: no.
        assert_eq!(sniff_media(b"MZ\x90\0\x03"), None);
        assert_eq!(sniff_media(b"#EXTM3U\n#EXTINF:1,\nhttp://x/a.ts"), None);
        assert_eq!(sniff_media(b"<!doctype html>"), None);
        assert_eq!(ffmpeg_guard(std::ffi::OsStr::new("/tmp/a.mp4"))[1], "file");
        assert_eq!(ffmpeg_guard(std::ffi::OsStr::new("http://127.0.0.1:5/x"))[1], "http,tcp");
    }

    #[test]
    fn names_read_as_they_are() {
        assert_eq!(plain_name("photo\u{202E}gnp.exe"), "photognp.exe");
        assert_eq!(plain_name("Ad\u{200B}min\n"), "Admin");
    }

    #[test]
    fn bare_links_become_links() {
        assert_eq!(autolink("see https://a.org/x. ok"), "see <https://a.org/x>. ok");
        assert_eq!(autolink("http://b.org"), "<http://b.org>");
        assert_eq!(autolink("[docs](https://a.org)"), "[docs](https://a.org)");
        assert_eq!(autolink("`curl https://a.org`"), "`curl https://a.org`");
        assert_eq!(autolink("a\n https://c.org!"), "a\n <https://c.org>!");
        let c = text_content("go https://a.org/x?y=1&z=2 now", "go https://a.org/x?y=1&z=2 now");
        let MessageType::Text(t) = c.msgtype else { panic!() };
        assert_eq!(t.body, "go https://a.org/x?y=1&z=2 now");
        let html = t.formatted.expect("formatted").body;
        assert!(html.contains("<a href=\"https://a.org/x?y=1&amp;z=2\">"), "{html}");
        // Plain text without links or Markdown stays plain.
        let c = text_content("hello there", "hello there");
        let MessageType::Text(t) = c.msgtype else { panic!() };
        assert!(t.formatted.is_none());
    }
}
