//! Creating rooms, room details, members and profile editing.

use crate::timeline::{self, PublicRoom};
use anyhow::{Context, Result, anyhow, bail};
use matrix_sdk::ruma::api::client::room::Visibility;
use matrix_sdk::ruma::api::client::room::create_room::v3::{Request as CreateRequest, RoomPreset};
use matrix_sdk::ruma::events::room::encryption::RoomEncryptionEventContent;
use matrix_sdk::ruma::events::room::history_visibility::HistoryVisibility;
use matrix_sdk::ruma::events::room::join_rules::JoinRule;
use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent};
use matrix_sdk::ruma::{OwnedMxcUri, OwnedRoomId, OwnedUserId, UserId};
use matrix_sdk::{Client, Room, RoomMemberships};
use serde::Deserialize;

/// Turns what people type for a server ("https://matrix.org/", "@me:x.org",
/// "matrix.org") into a bare server name.
pub fn normalize_server(input: &str) -> Option<String> {
    let mut s = input.trim();
    for p in ["https://", "http://"] {
        s = s.strip_prefix(p).unwrap_or(s);
    }
    let s = s.split('/').next().unwrap_or_default();
    // An MXID or alias: keep the part after the first ':'.
    let s = if s.starts_with(['@', '#', '!']) { s.split_once(':').map(|(_, h)| h).unwrap_or(s) } else { s };
    (!s.is_empty()).then(|| s.to_lowercase())
}

/// Searches a room directory. Asks our own homeserver first (it fetches
/// other servers' directories over federation). Many servers refuse that,
/// so for another server we then ask that server directly, but only with
/// "Ask a file's own server" on: that request is anonymous but shows it
/// our IP (unless a proxy is set).
pub async fn public_rooms(client: &Client, server: &str, search: &str, since: Option<String>) -> Result<(Vec<PublicRoom>, Option<String>)> {
    let server = normalize_server(server);
    let own = client.homeserver().host_str().map(str::to_lowercase);
    let via_own = timeline::public_rooms(client, server.as_deref(), search, since.clone()).await;
    match (via_own, server) {
        (Ok(r), _) => Ok(r),
        (Err(e), Some(s)) if Some(&s) != own.as_ref() && client.user_id().is_none_or(|u| u.server_name().as_str() != s) => {
            if !crate::media_fetch::asks_other_servers() {
                return Err(anyhow!("your server couldn't list {s}'s rooms ({e:#}). Turning on \"Ask a file's own server\" in Settings → Privacy lets Whisker ask {s} itself (it then sees your IP address, unless the account uses a proxy)"));
            }
            directly(client, &s, search, since)
                .await
                .map_err(|e2| anyhow!("your server couldn't list {s}'s rooms ({e:#}), and {s} didn't answer directly either ({e2:#})"))
        }
        (Err(e), _) => Err(e),
    }
}

#[derive(Deserialize)]
struct WellKnown {
    #[serde(rename = "m.homeserver")]
    homeserver: Option<WellKnownHs>,
}
#[derive(Deserialize)]
struct WellKnownHs {
    base_url: String,
}
#[derive(Deserialize)]
struct DirPage {
    #[serde(default)]
    chunk: Vec<DirRoom>,
    next_batch: Option<String>,
}
#[derive(Deserialize)]
struct DirRoom {
    room_id: OwnedRoomId,
    name: Option<String>,
    canonical_alias: Option<String>,
    topic: Option<String>,
    #[serde(default)]
    num_joined_members: u64,
    avatar_url: Option<OwnedMxcUri>,
}

pub(crate) fn scheme_for(server: &str) -> &'static str {
    let host = server.split(':').next().unwrap_or_default();
    if matches!(host, "localhost" | "127.0.0.1" | "[::1]") { "http" } else { "https" }
}

/// Lists a remote server's public rooms with its client API, anonymously.
async fn directly(client: &Client, server: &str, search: &str, since: Option<String>) -> Result<(Vec<PublicRoom>, Option<String>)> {
    let http = client.http_client();
    let origin = format!("{}://{server}", scheme_for(server));
    let base = match http.get(format!("{origin}/.well-known/matrix/client")).send().await {
        Ok(r) if r.status().is_success() => r
            .json::<WellKnown>()
            .await
            .ok()
            .and_then(|w| w.homeserver)
            .map(|h| h.base_url.trim_end_matches('/').to_owned())
            // Never from https down to plain http.
            .filter(|b| b.starts_with("https://") || origin.starts_with("http://"))
            .unwrap_or_else(|| origin.clone()),
        _ => origin.clone(),
    };
    // GET doesn't need a login (POST, which can search, does), so search
    // within each page here.
    let mut url = format!("{base}/_matrix/client/v3/publicRooms?limit=100");
    if let Some(s) = since {
        url.push_str(&format!("&since={}", urlencode(&s)));
    }
    let resp = http.get(url).send().await.context("no answer")?;
    if !resp.status().is_success() {
        bail!("it answered {}", resp.status());
    }
    let page: DirPage = resp.json().await.context("unexpected answer")?;
    let q = search.trim().to_lowercase();
    let rooms = page
        .chunk
        .into_iter()
        .filter(|r| {
            q.is_empty()
                || [&r.name, &r.canonical_alias, &r.topic].iter().any(|f| f.as_ref().is_some_and(|t| t.to_lowercase().contains(&q)))
        })
        .map(|r| PublicRoom {
            name: r.name.clone().or_else(|| r.canonical_alias.clone()).unwrap_or_else(|| r.room_id.to_string()),
            alias: r.canonical_alias,
            topic: r.topic,
            members: r.num_joined_members,
            avatar: r.avatar_url,
            room_id: r.room_id,
        })
        .collect();
    Ok((rooms, page.next_batch))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub struct NewRoom {
    pub name: String,
    pub topic: String,
    /// Listed in the directory and joinable by anyone.
    pub public: bool,
    /// Local part of the address for public rooms: "cats" → #cats:server.
    pub alias: String,
    pub encrypted: bool,
    pub invite: Vec<OwnedUserId>,
    /// Secure room options (docs/SECURE_ROOMS.md), fixed for good.
    pub secure: crate::secure::Kind,
    /// A direct message with the one person invited: no name needed, and
    /// marked as a DM for both (other apps list it with their chats).
    pub direct: bool,
    /// A space (a folder of rooms) instead of a room: never encrypted (its
    /// list of rooms is what servers show to who may join).
    pub space: bool,
}

/// The notice a post-quantum room starts with: other apps can read it, and
/// learn why the rest of the room looks empty.
pub const SECURE_NOTICE: &str = "🔒 This is a Whisker secure room. Its messages have a post-quantum lock that only Whisker can open, so other apps show nothing here. Open it in Whisker to read and send.";

pub fn parse_users(s: &str) -> Result<Vec<OwnedUserId>> {
    s.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| u.try_into().map_err(|_| anyhow!("“{u}” isn't a user id like @name:server")))
        .collect()
}

pub async fn create_room(client: &Client, r: NewRoom) -> Result<Room> {
    let secure = r.secure;
    let (name, topic) = (r.name.trim().to_owned(), r.topic.trim().to_owned());
    let invited = r.invite.clone();
    let space = r.space;
    let req = create_request(r)?;
    let room = client.create_room(req).await.map_err(|e| anyhow!("couldn't create the room: {e}"))?;
    // Known as a space straight away: its creation event only arrives with
    // the next sync, and until then it opened as a chat.
    if space {
        timeline::mark_space(room.room_id());
    }
    if !secure.any() {
        return Ok(room);
    }
    crate::secure::note_kind(&room, secure);
    if secure.hidden_state && (!name.is_empty() || !topic.is_empty()) {
        wait_for_hidden_state(&room).await?;
        // The hidden name's key goes to the members known when it's sent:
        // sent before the invitations synced, those invited never got it
        // and saw a list of names instead.
        wait_for_invited(&room, &invited).await;
    }
    if secure.hidden_state && !name.is_empty() {
        room.set_name(name).await.context("the room was made, but its hidden name couldn't be set; set it again in the room's settings")?;
    }
    if secure.hidden_state {
        if !topic.is_empty() {
            room.set_room_topic(&topic).await.context("the room was made, but its hidden topic couldn't be set; set it again in the room's settings")?;
        }
    }
    if secure.pq {
        // Plain Megolm on purpose: readable by other apps, so they know.
        use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
        let _ = room.send(RoomMessageEventContent::notice_plain(SECURE_NOTICE)).with_request_config(timeline::send_config()).await;
        if let Err(e) = crate::secure::announce(&room).await {
            tracing::warn!("couldn't announce this device's post-quantum key: {e:#}");
        }
    }
    Ok(room)
}

/// The request that makes a room.
fn create_request(r: NewRoom) -> Result<CreateRequest> {
    if r.direct {
        if r.public {
            bail!("a direct message can't be public");
        }
        if r.invite.len() != 1 {
            bail!("a direct message is with one person: give their address, like @name:server");
        }
    } else if r.name.trim().is_empty() {
        bail!("give the room a name");
    }
    if r.space && (r.direct || r.encrypted || r.secure.any()) {
        bail!("a space can't be encrypted or a direct message");
    }
    let secure = r.secure;
    if secure.any() && (r.public || !r.encrypted) {
        bail!("a secure room must be private and encrypted");
    }
    let (name, topic) = (r.name.trim().to_owned(), r.topic.trim().to_owned());
    let mut req = CreateRequest::new();
    // A hidden name and topic are sent encrypted once the room exists: in
    // the request, the server would make them in plain text.
    if !secure.hidden_state {
        req.name = Some(name.clone()).filter(|n| !n.is_empty());
        req.topic = Some(topic.clone()).filter(|t| !t.is_empty());
    }
    req.is_direct = r.direct;
    req.invite = r.invite;
    if secure.any() {
        let content = serde_json::json!({ crate::secure::CREATE_KEY: secure.creation() });
        req.creation_content = Some(matrix_sdk::ruma::serde::Raw::from_json(serde_json::value::to_raw_value(&content)?));
    }
    if r.space {
        let content = serde_json::json!({ "type": "m.space" });
        req.creation_content = Some(matrix_sdk::ruma::serde::Raw::from_json(serde_json::value::to_raw_value(&content)?));
    }
    if r.public {
        req.preset = Some(RoomPreset::PublicChat);
        req.visibility = Visibility::Public;
        let alias = r.alias.trim().trim_start_matches('#').split(':').next().unwrap_or_default().to_owned();
        if !alias.is_empty() {
            req.room_alias_name = Some(alias);
        }
    } else if !r.encrypted {
        // Servers set to encrypt invite-only rooms by default (Synapse's
        // and anoncat's `encryption_enabled_by_default_for_room_type:
        // invite`) go by the preset, whatever the request asks: a private
        // room asked for without encryption came out encrypted. So it's
        // made with the public preset and made invite-only in its first
        // state instead; it isn't listed (the visibility stays private).
        req.preset = Some(RoomPreset::PublicChat);
        let ev = serde_json::json!({ "type": "m.room.join_rules", "state_key": "", "content": { "join_rule": "invite" } });
        req.initial_state.push(matrix_sdk::ruma::serde::Raw::from_json(serde_json::value::to_raw_value(&ev)?));
    } else if r.direct {
        // Both of you can change its settings, as in other apps' DMs.
        req.preset = Some(RoomPreset::TrustedPrivateChat);
    } else {
        req.preset = Some(RoomPreset::PrivateChat);
    }
    if r.encrypted {
        let mut content = serde_json::to_value(RoomEncryptionEventContent::with_recommended_defaults())?;
        if secure.hidden_state {
            content["io.element.msc4362.encrypt_state_events"] = true.into();
        }
        let ev = serde_json::json!({ "type": "m.room.encryption", "state_key": "", "content": content });
        req.initial_state.push(matrix_sdk::ruma::serde::Raw::from_json(serde_json::value::to_raw_value(&ev)?));
    }
    Ok(req)
}

/// Changes who can join `room`: "invite" (only people invited), "public"
/// (anyone), or "space" (members of any of your spaces that list it, as
/// Element's "Space members"; it must be in one first).
pub async fn set_join_rule(client: &Client, room: &Room, rule: &str) -> Result<()> {
    let content = match rule {
        "invite" => serde_json::json!({ "join_rule": "invite" }),
        "public" => serde_json::json!({ "join_rule": "public" }),
        "space" => {
            let mut spaces = Vec::new();
            for s in client.joined_rooms() {
                if timeline::is_space(&s) && timeline::read_space_children(&s).await.iter().any(|c| c == room.room_id()) {
                    spaces.push(serde_json::json!({ "type": "m.room_membership", "room_id": s.room_id() }));
                }
            }
            if spaces.is_empty() {
                anyhow::bail!("Add this room to a space first (in the space's info), then its members can join.");
            }
            serde_json::json!({ "join_rule": "restricted", "allow": spaces })
        }
        _ => anyhow::bail!("unknown join rule {rule}"),
    };
    room.send_state_event_raw("m.room.join_rules", "", content).await.context("couldn't change who can join (it may need an admin)")?;
    Ok(())
}

/// Lists `child` in `space` (or takes it out, `add` false), and says so in
/// the room too when allowed there (`m.space.parent`), as other apps do.
pub async fn set_space_child(client: &Client, space: &Room, child: &matrix_sdk::ruma::RoomId, add: bool) -> Result<()> {
    let via: Vec<String> = client.user_id().map(|u| u.server_name().to_string()).into_iter().collect();
    let content = if add { serde_json::json!({ "via": via }) } else { serde_json::json!({}) };
    space.send_state_event_raw("m.space.child", child.as_str(), content).await.context("couldn't change the space's rooms (it may need a moderator)")?;
    if let Some(room) = client.get_room(child) {
        let parent = if add { serde_json::json!({ "via": via, "canonical": true }) } else { serde_json::json!({}) };
        if let Err(e) = room.send_state_event_raw("m.space.parent", space.room_id().as_str(), parent).await {
            tracing::debug!("the room itself doesn't say its space: {e}");
        }
    }
    timeline::space_changed(space.room_id());
    Ok(())
}

/// Moves a chat to one with the post-quantum lock: a new room with the
/// same name and topic (hidden again if they were), everyone in this one
/// invited, and a notice here saying where it went. A chat with one person
/// becomes a new direct chat with them. This room is left as it is.
pub async fn move_to_pq(client: &Client, room: &Room) -> Result<Room> {
    use matrix_sdk::RoomMemberships;
    if !can_move_to_pq(room).await {
        bail!("only the room's admins can move it to the post-quantum lock");
    }
    let me = room.own_user_id().to_owned();
    let invite: Vec<OwnedUserId> = room.members(RoomMemberships::JOIN | RoomMemberships::INVITE).await?.into_iter().map(|m| m.user_id().to_owned()).filter(|u| *u != me).collect();
    if invite.is_empty() {
        bail!("nobody else is in this chat to move with");
    }
    let direct = invite.len() == 1 && room.is_direct().await.unwrap_or(false);
    let hidden = crate::secure::kind(room).await.hidden_state;
    let name = if direct { String::new() } else { room.name().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Post-quantum room".to_owned()) };
    let topic = if direct { String::new() } else { room.topic().unwrap_or_default() };
    let new = create_room(
        client,
        NewRoom { name, topic, public: false, alias: String::new(), encrypted: true, invite, secure: crate::secure::Kind { pq: true, hidden_state: hidden }, direct, space: false },
    )
    .await?;
    use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
    let link = format!("https://matrix.to/#/{}", new.room_id());
    let text = if direct {
        format!("I've moved our chat to one with Whisker's post-quantum lock: accept my invitation to carry on there (it needs Whisker). {link}")
    } else {
        format!("This room has moved to one with Whisker's post-quantum lock, and everyone here was invited: accept the invitation to carry on there (it needs Whisker). {link}")
    };
    if let Err(e) = crate::secure::send_content(room, RoomMessageEventContent::notice_plain(text), None, Some(timeline::send_config())).await {
        tracing::info!("moved, but couldn't say so in the old chat: {e:#}");
    }
    Ok(new)
}

/// Waits (a little) until the SDK knows everyone invited, so keys go to
/// them too.
async fn wait_for_invited(room: &Room, invited: &[OwnedUserId]) {
    use matrix_sdk::ruma::events::room::member::MembershipState;
    for _ in 0..40 {
        let mut all = true;
        for u in invited {
            if !matches!(room.get_member_no_sync(u).await, Ok(Some(m)) if matches!(m.membership(), MembershipState::Invite | MembershipState::Join)) {
                all = false;
                break;
            }
        }
        if all {
            return;
        }
        let _ = room.sync_members().await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    tracing::warn!("{}: not every invitation synced; those invited may not see the hidden name until it's set again", room.room_id());
}

/// Waits (a little) until the SDK knows a room's state is encrypted: what's
/// set before then would go out in plain text, so it's refused instead.
async fn wait_for_hidden_state(room: &Room) -> Result<()> {
    for _ in 0..40 {
        if room.encryption_state().is_state_encrypted() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    bail!("the server hasn't confirmed that this room's name and topic are hidden, so they weren't set; set them in the room's settings in a moment")
}

#[derive(Debug, Clone, Default)]
pub struct RoomDetails {
    pub name: String,
    pub topic: String,
    pub alias: String,
    pub avatar: Option<OwnedMxcUri>,
    pub encrypted: bool,
    pub join_rule: String,
    /// Who can join, for the choice in Room info: "invite", "space",
    /// "public", or "other" (asking to join, or something unknown).
    pub join_kind: String,
    /// May change who can join.
    pub can_set_join: bool,
    pub history: String,
    /// What a secure room hides and locks, and who can't read it.
    pub secure: String,
    pub members: u64,
    pub can_edit: bool,
    /// May change the room's picture.
    pub can_set_avatar: bool,
    pub can_invite: bool,
    /// May move the room to one with the post-quantum lock (see
    /// [`can_move_to_pq`]).
    pub can_move_pq: bool,
    /// Has the post-quantum lock.
    pub pq: bool,
    /// Pinned messages (where rooms usually keep their rules), newest pin first: (who wrote it, its text, its id).
    pub pinned: Vec<(String, String, String)>,
}

/// For room info: what a secure room hides and locks.
async fn secure_note(room: &Room) -> String {
    let k = crate::secure::kind(room).await;
    let mut parts = Vec::new();
    if k.hidden_state {
        parts.push("🔒 The name and topic are hidden from servers.".to_owned());
    }
    if k.pq {
        let who = match crate::secure::unreadable_devices(room).await {
            Ok(0) => " Every device here can read it.".to_owned(),
            Ok(1) => " 1 device here can't read it (not Whisker, not vouched for by its owner, or its key isn't in yet).".to_owned(),
            Ok(n) => format!(" {n} devices here can't read it (not Whisker, not vouched for by their owners, or their keys aren't in yet)."),
            Err(_) => String::new(),
        };
        parts.push(format!("🔒 Post-quantum lock (experimental): only Whisker reads this room.{who}"));
    }
    parts.join("\n")
}

/// Whether you may move `room` to one with the post-quantum lock: its
/// admins only (power level 100 or more, or its creator), since moving
/// invites everyone in it, so nobody can spam a room's members with
/// invitations that way. In a chat with one other person, either of you.
pub async fn can_move_to_pq(room: &Room) -> bool {
    let me = room.own_user_id();
    if room.is_direct().await.unwrap_or(false) && room.joined_members_count() + room.invited_members_count() <= 2 {
        return true;
    }
    match room.power_levels().await {
        Ok(pl) => match pl.for_user(me) {
            UserPowerLevel::Int(i) => i64::from(i) >= 100,
            _ => true,
        },
        Err(_) => false,
    }
}

pub async fn details(room: &Room) -> RoomDetails {
    let me = room.own_user_id().to_owned();
    let (can_edit, can_set_avatar, can_invite, can_set_join) = match room.power_levels().await {
        Ok(pl) => (
            pl.user_can_send_state(&me, matrix_sdk::ruma::events::StateEventType::RoomTopic),
            pl.user_can_send_state(&me, matrix_sdk::ruma::events::StateEventType::RoomAvatar),
            pl.user_can_invite(&me),
            pl.user_can_send_state(&me, matrix_sdk::ruma::events::StateEventType::RoomJoinRules),
        ),
        Err(_) => (false, false, false, false),
    };
    let join_kind = match room.join_rule() {
        Some(JoinRule::Public) => "public",
        Some(JoinRule::Invite) | None => "invite",
        Some(JoinRule::Restricted(_)) => "space",
        _ => "other",
    };
    let join_rule = match room.join_rule() {
        Some(JoinRule::Public) => "Anyone can join",
        Some(JoinRule::Invite) => "Invite only",
        Some(JoinRule::Knock) => "Ask to join",
        Some(JoinRule::Restricted(_)) | Some(JoinRule::KnockRestricted(_)) => "Members of a space can join",
        _ => "Private",
    };
    let history = match room.history_visibility_or_default() {
        HistoryVisibility::WorldReadable => "History: anyone, even without joining",
        HistoryVisibility::Shared => "History: all members, including before they joined",
        HistoryVisibility::Invited => "History: members, from when they were invited",
        HistoryVisibility::Joined => "History: members, from when they joined",
        _ => "",
    };
    // Pinned messages from the local cache when it has them, all at once,
    // alongside the description (which may need the server).
    let pins = room.pinned_event_ids().unwrap_or_default().into_iter().rev().take(50).map(|id| async move {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), room.load_or_fetch_event(&id, None)).await.ok()?.ok()?;
        match crate::secure::opened(room, &ev).await.ok()?.deserialize() {
            Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(m)))) => {
                let who = timeline::member_profile(room, &m.sender).await.0.unwrap_or_else(|| m.sender.localpart().to_owned());
                Some((who, timeline::message_body(&m.content.msgtype).0, id.to_string()))
            }
            _ => None,
        }
    });
    let (pinned, topic, secure) = tokio::join!(futures_util::future::join_all(pins), topic(room), secure_note(room));
    let pinned: Vec<(String, String, String)> = pinned.into_iter().flatten().collect();
    RoomDetails {
        name: timeline::room_name(room).await,
        topic,
        alias: room
            .canonical_alias()
            .map(|a| a.to_string())
            .unwrap_or_default(),
        avatar: room.avatar_url(),
        encrypted: room.encryption_state().is_encrypted(),
        join_rule: join_rule.into(),
        join_kind: join_kind.into(),
        can_set_join,
        history: history.into(),
        secure,
        members: room.joined_members_count(),
        can_edit,
        can_set_avatar,
        can_invite,
        can_move_pq: can_move_to_pq(room).await,
        pq: crate::secure::kind(room).await.pq,
        pinned,
    }
}

/// The room's description. When the usual reading has none (a description
/// the SDK couldn't read, or one not synced yet), reads the description
/// event itself: from the store, then from the server.
pub async fn topic(room: &Room) -> String {
    use matrix_sdk::ruma::events::StateEventType;
    if let Some(t) = room.topic().filter(|t| !t.trim().is_empty()) {
        return t;
    }
    if let Ok(Some(raw)) = room.get_state_event(StateEventType::RoomTopic, "").await {
        let json = match &raw {
            matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Sync(r) => {
                r.json().get().to_owned()
            }
            matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Stripped(r) => {
                r.json().get().to_owned()
            }
        };
        if let Some(t) = serde_json::from_str::<serde_json::Value>(&json)
            .ok()
            .and_then(|v| topic_text(&v))
        {
            return t;
        }
    }
    let req = matrix_sdk::ruma::api::client::state::get_state_event_for_key::v3::Request::new(
        room.room_id().to_owned(),
        StateEventType::RoomTopic,
        String::new(),
    );
    // Usually there's simply no description (the server says 404): don't
    // hold the room's info page up for long over it.
    match tokio::time::timeout(std::time::Duration::from_secs(3), room.client().send(req)).await {
        Ok(Ok(resp)) => serde_json::from_str::<serde_json::Value>(resp.event_or_content.get())
            .ok()
            .and_then(|v| topic_text(&v))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// The text of a description event, or of its content: the plain `topic`,
/// else the plain (or first) text of the richer `m.topic`, in either the
/// current shape or the older list one.
fn topic_text(v: &serde_json::Value) -> Option<String> {
    let content = v.get("content").filter(|c| c.is_object()).unwrap_or(v);
    if let Some(t) = content
        .get("topic")
        .and_then(|t| t.as_str())
        .filter(|t| !t.trim().is_empty())
    {
        return Some(t.to_owned());
    }
    let block = content.get("m.topic")?;
    let texts = block.get("m.text").unwrap_or(block).as_array()?;
    let pick = texts
        .iter()
        .find(|t| {
            t.get("mimetype")
                .and_then(|m| m.as_str())
                .is_none_or(|m| m == "text/plain")
        })
        .or(texts.first())?;
    let body = pick.get("body")?.as_str()?;
    let plain = if pick.get("mimetype").and_then(|m| m.as_str()) == Some("text/html") {
        html_to_text(body)
    } else {
        body.to_owned()
    };
    Some(plain).filter(|t| !t.trim().is_empty())
}

/// Rough plain text of a bit of HTML: tags dropped, line breaks kept.
fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('>') else {
            rest = "";
            break;
        };
        let tag = rest[i + 1..i + j]
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            tag.as_str(),
            "br" | "p"
                | "div"
                | "li"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "tr"
                | "blockquote"
        ) && !out.ends_with('\n')
            && !out.is_empty()
        {
            out.push('\n');
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_owned()
}

#[derive(Debug, Clone)]
pub struct Member {
    pub user_id: OwnedUserId,
    pub name: String,
    pub avatar: Option<OwnedMxcUri>,
    pub level: i64,
}

/// Joined members, admins and moderators first. Fetches the full list from
/// the server the first time (sync only sends the members it needs).
pub async fn members(room: &Room) -> Result<Vec<Member>> {
    Ok(sorted(room.members(RoomMemberships::JOIN).await?))
}

/// Joined members this device already knows, without asking the server
/// (instant, but maybe not everyone until [`members`] has run once).
pub async fn members_cached(room: &Room) -> Result<Vec<Member>> {
    Ok(sorted(room.members_no_sync(RoomMemberships::JOIN).await?))
}

fn sorted(list: Vec<matrix_sdk::room::RoomMember>) -> Vec<Member> {
    let mut out: Vec<Member> = list
        .into_iter()
        .map(|m| Member {
            name: m.display_name().map(str::to_owned).unwrap_or_else(|| m.user_id().localpart().to_owned()),
            avatar: m.avatar_url().map(ToOwned::to_owned),
            level: match m.normalized_power_level() {
                UserPowerLevel::Int(i) => i.into(),
                _ => i64::MAX,
            },
            user_id: m.user_id().to_owned(),
        })
        .collect();
    out.sort_by(|a, b| b.level.cmp(&a.level).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

pub fn role_name(level: i64) -> String {
    match level {
        i64::MAX => "Creator".into(),
        100.. => "Admin".into(),
        50..=99 => "Moderator".into(),
        1..=49 => format!("Power {level}"),
        _ => String::new(),
    }
}

/// How long an invite may wait for an answer. One to another server waits
/// for that server, which may be slow or never answer.
const INVITE_WAIT: std::time::Duration = std::time::Duration::from_secs(45);

/// Invites each of `users` (as typed: ids split by commas or spaces), each
/// on its own: one that fails doesn't stop the rest. What happened to each.
pub async fn invite(room: &Room, users: &str) -> Result<Vec<(OwnedUserId, Result<()>)>> {
    let users = parse_users(users)?;
    if users.is_empty() {
        bail!("enter at least one user id");
    }
    let mut out = Vec::new();
    for u in users {
        let r = match tokio::time::timeout(INVITE_WAIT, room.invite_user_by_id(&u)).await {
            Ok(Ok(())) => Ok(()),
            // The server's own words when it gave any ("Request to x.org
            // failed." names the server that wouldn't take it).
            Ok(Err(e)) => Err(match e.as_client_api_error().map(|api| (api.status_code, &api.body)) {
                Some((code, matrix_sdk::ruma::api::error::ErrorBody::Standard(b))) => {
                    anyhow!("{} ({}, {})", b.message, b.kind.errcode(), code.as_u16())
                }
                _ => anyhow!("{e}"),
            }),
            Err(_) => Err(anyhow!("no answer in {} seconds (their server, {}, may be down or slow)", INVITE_WAIT.as_secs(), u.server_name())),
        };
        if let Err(e) = &r {
            tracing::warn!("couldn't invite {u} to {}: {e:#}", room.room_id());
        }
        out.push((u, r));
    }
    Ok(out)
}

pub async fn edit(room: &Room, name: &str, topic: &str) -> Result<()> {
    if crate::secure::known_kind(room).await.context("couldn't check how this room was made")?.hidden_state {
        wait_for_hidden_state(room).await?;
    }
    let current = timeline::room_name(room).await;
    if !name.trim().is_empty() && name.trim() != current {
        room.set_name(name.trim().to_owned()).await?;
    }
    if topic.trim() != room.topic().unwrap_or_default().trim() {
        room.set_room_topic(topic.trim()).await?;
    }
    Ok(())
}

/// Sets our display name on the server (visible to everyone we share a room with).
pub async fn set_display_name(client: &Client, name: &str) -> Result<()> {
    let name = name.trim();
    client.account().set_display_name(Some(name).filter(|n| !n.is_empty())).await?;
    Ok(())
}

/// Most pixels a side of a profile or room picture.
const AVATAR_PX: u32 = 1024;

/// A picture redrawn from its pixels, so nothing else in the file goes
/// along: no camera data or location (EXIF, XMP), no character card text
/// in a PNG. Avatars are public, readable by anyone. PNG when it has
/// see-through parts, else JPEG; shrunk to [`AVATAR_PX`].
pub fn clean_avatar(data: Vec<u8>) -> Result<(mime_guess::Mime, Vec<u8>)> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format().context("can't read that picture")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().context("pick a PNG, JPEG, WebP or GIF picture")?;
    let img = if img.width() > AVATAR_PX || img.height() > AVATAR_PX { img.thumbnail(AVATAR_PX, AVATAR_PX) } else { img };
    let mut out = std::io::Cursor::new(Vec::new());
    if img.color().has_alpha() {
        image::DynamicImage::ImageRgba8(img.to_rgba8()).write_to(&mut out, image::ImageFormat::Png)?;
        Ok((mime_guess::mime::IMAGE_PNG, out.into_inner()))
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode_image(&image::DynamicImage::ImageRgb8(img.to_rgb8()))?;
        Ok((mime_guess::mime::IMAGE_JPEG, out.into_inner()))
    }
}

async fn cleaned(data: Vec<u8>) -> Result<(mime_guess::Mime, Vec<u8>)> {
    tokio::task::spawn_blocking(move || clean_avatar(data)).await?
}

/// Uploads a picture and makes it our avatar; `None` removes it.
pub async fn set_avatar(client: &Client, image: Option<&std::path::Path>) -> Result<()> {
    match image {
        Some(p) => {
            let data = crate::memfiles::read(p).await.context("can't read that file")?;
            let (mime, data) = cleaned(data).await?;
            client.account().upload_avatar(&mime, data).await?;
        }
        None => client.account().set_avatar_url(None).await?,
    }
    Ok(())
}

/// Makes picture bytes (PNG, JPEG, …) our avatar.
pub async fn set_avatar_data(client: &Client, data: Vec<u8>) -> Result<()> {
    if !matches!(data.get(..4), Some([0x89, b'P', b'N', b'G']) | Some([0xff, 0xd8, ..])) {
        bail!("the picture must be a PNG or JPEG");
    }
    // A character card's PNG carries the whole card: only the picture goes.
    let (mime, data) = cleaned(data).await?;
    client.account().upload_avatar(&mime, data).await?;
    Ok(())
}

/// Uploads a picture and makes it the room's icon; `None` removes it.
pub async fn set_room_avatar(room: &Room, image: Option<&std::path::Path>) -> Result<()> {
    // The picture file itself would be readable on the server (only its
    // address is hidden): not until it can be sent encrypted too.
    if image.is_some() && crate::secure::known_kind(room).await.context("couldn't check how this room was made")?.hidden_state {
        bail!("rooms with a hidden name can't have a picture yet: the picture itself would be readable on the server");
    }
    match image {
        Some(p) => {
            let data = crate::memfiles::read(p).await.context("can't read that file")?;
            let (mime, data) = cleaned(data).await?;
            room.upload_avatar(&mime, data, None).await?;
        }
        None => {
            room.remove_avatar().await?;
        }
    }
    Ok(())
}

pub fn is_me(client: &Client, user: &UserId) -> bool {
    client.user_id() == Some(user)
}

/// Accepts an invitation. If the plain join fails (the server picks which
/// remote server to join through, and that one may hand back an incomplete
/// room history), retries naming other servers to join through: the
/// inviter's, the room's own and those of members we know of.
pub async fn accept_invite(room: &Room) -> Result<()> {
    let first = match room.join().await {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let own = room.own_user_id().server_name().to_owned();
    let mut via: Vec<matrix_sdk::ruma::OwnedServerName> = Vec::new();
    if let Ok(invite) = room.invite_details().await {
        via.push(invite.inviter_id.server_name().to_owned());
    }
    if let Some(s) = room.room_id().server_name() {
        via.push(s.to_owned());
    }
    if let Ok(members) = room.members_no_sync(RoomMemberships::JOIN).await {
        via.extend(members.iter().map(|m| m.user_id().server_name().to_owned()));
    }
    let mut seen = std::collections::BTreeSet::new();
    via.retain(|s| *s != own && seen.insert(s.clone()));
    via.truncate(5);
    let err = if via.is_empty() {
        first
    } else {
        match room.client().join_room_by_id_or_alias(room.room_id().into(), &via).await {
            Ok(_) => return Ok(()),
            Err(e) => e,
        }
    };
    let msg = err.to_string();
    if msg.contains("auth event") || msg.contains("M_NOT_FOUND") {
        bail!(
            "Your homeserver couldn't join: it failed to process the room's history from the other servers \
             (tried {}). This is a problem on your server, not in Whisker; other apps on this account will \
             hit it too. Server said: {msg}",
            if via.is_empty() { "its default".to_owned() } else { via.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ") }
        );
    }
    Err(err.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_servers() {
        assert_eq!(normalize_server("https://Matrix.org/"), Some("matrix.org".into()));
        assert_eq!(normalize_server("@me:tchncs.de"), Some("tchncs.de".into()));
        assert_eq!(normalize_server("#room:envs.net"), Some("envs.net".into()));
        assert_eq!(normalize_server("  "), None);
        assert_eq!(normalize_server("127.0.0.1:8008"), Some("127.0.0.1:8008".into()));
    }

    #[test]
    fn reads_descriptions_in_every_shape() {
        let plain = serde_json::json!({"content": {"topic": "Be nice"}});
        assert_eq!(topic_text(&plain).as_deref(), Some("Be nice"));
        let current = serde_json::json!({"topic": "", "m.topic": {"m.text": [{"body": "<p>Rule 1</p><p>Rule &amp; 2</p>", "mimetype": "text/html"}]}});
        assert_eq!(topic_text(&current).as_deref(), Some("Rule 1\nRule & 2"));
        let older = serde_json::json!({"m.topic": [{"body": "<b>x</b>", "mimetype": "text/html"}, {"body": "Plain rules"}]});
        assert_eq!(topic_text(&older).as_deref(), Some("Plain rules"));
        assert_eq!(topic_text(&serde_json::json!({"topic": " "})), None);
    }

    #[test]
    fn parses_users() {
        assert_eq!(parse_users("@a:x.org, @b:y.org").unwrap().len(), 2);
        assert!(parse_users("bob").is_err());
    }
}

/// A room seen from outside, before joining: what it is, and its newest
/// messages when anyone may read them ("world readable" history).
#[derive(Debug, Clone)]
pub struct Preview {
    pub room_id: OwnedRoomId,
    pub name: String,
    pub alias: Option<String>,
    pub topic: Option<String>,
    pub avatar: Option<OwnedMxcUri>,
    pub members: u64,
    pub is_space: bool,
    /// Anyone may read its history, so `messages` could be fetched.
    pub readable: bool,
    /// Its messages are end-to-end encrypted: only members can read them.
    pub encrypted: bool,
    /// Servers to join through.
    pub via: Vec<matrix_sdk::ruma::OwnedServerName>,
    /// Oldest first.
    pub messages: Vec<timeline::HistoryItem>,
    pub reactions: Vec<timeline::Reaction>,
    /// Why there are no messages, when there aren't.
    pub note: Option<String>,
}

/// Looks at a room (`!id:server` or `#alias:server`) without joining it.
pub async fn preview(client: &Client, id_or_alias: &str, mut via: Vec<matrix_sdk::ruma::OwnedServerName>) -> Result<Preview> {
    use matrix_sdk::ruma::OwnedRoomOrAliasId;
    let target: OwnedRoomOrAliasId = id_or_alias.trim().try_into().map_err(|_| anyhow!("that isn't a room address like #room:server"))?;
    if let Some(s) = target.server_name() {
        via.push(s.to_owned());
    }
    via.dedup();
    let summary = client.get_room_preview(&target, via.clone()).await.context("the server wouldn't describe that room")?;
    let room_id = summary.room_id.clone();
    let name = summary.name.clone().or_else(|| summary.canonical_alias.as_ref().map(|a| a.to_string())).unwrap_or_else(|| room_id.to_string());
    let mut p = Preview {
        name,
        alias: summary.canonical_alias.map(|a| a.to_string()),
        topic: summary.topic,
        avatar: summary.avatar_url,
        members: summary.num_joined_members,
        is_space: matches!(summary.room_type, Some(matrix_sdk::ruma::room::RoomType::Space)),
        readable: summary.is_world_readable.unwrap_or(false),
        encrypted: false,
        via,
        messages: Vec::new(),
        reactions: Vec::new(),
        note: None,
        room_id,
    };
    // Some servers don't say whether it's readable: just try.
    match preview_messages(client, &p.room_id).await {
        Ok((messages, reactions, encrypted)) => {
            p.readable = true;
            p.encrypted = encrypted;
            p.messages = messages;
            p.reactions = reactions;
            if p.messages.is_empty() {
                p.note = Some(if encrypted { "Its messages are encrypted: only members can read them.".into() } else { "No messages yet.".into() });
            }
        }
        Err(e) => {
            tracing::debug!("no preview of {}'s messages: {e:#}", p.room_id);
            p.readable = false;
            p.note = Some("Only members can read this room's messages. Join to see them.".into());
        }
    }
    Ok(p)
}

/// The newest messages of a room we're not in, if its history is open to
/// anyone. Encrypted ones are left out; the flag says there were some.
async fn preview_messages(client: &Client, room_id: &matrix_sdk::ruma::RoomId) -> Result<(Vec<timeline::HistoryItem>, Vec<timeline::Reaction>, bool)> {
    use matrix_sdk::ruma::api::client::filter::{LazyLoadOptions, RoomEventFilter};
    use matrix_sdk::ruma::api::client::message::get_message_events::v3::Request;
    use matrix_sdk::ruma::events::room::member::RoomMemberEventContent;
    use matrix_sdk::ruma::events::{AnyStateEvent, StateEvent};
    let mut req = Request::backward(room_id.to_owned());
    req.limit = matrix_sdk::ruma::UInt::from(50u32);
    let mut filter = RoomEventFilter::default();
    filter.lazy_load_options = LazyLoadOptions::Enabled { include_redundant_members: false };
    req.filter = filter;
    let res = client.send(req).await?;
    // Names and pictures of the people in the page.
    let mut people = std::collections::HashMap::new();
    for raw in &res.state {
        if let Ok(AnyStateEvent::RoomMember(StateEvent::Original(m))) = raw.deserialize() {
            let RoomMemberEventContent { displayname, avatar_url, .. } = m.content;
            if let Ok(user) = OwnedUserId::try_from(m.state_key.as_str()) {
                people.insert(user, (displayname, avatar_url));
            }
        }
    }
    let (mut out, mut reactions, mut edits, mut encrypted) = (Vec::new(), Vec::new(), std::collections::HashMap::new(), false);
    // Newest first: an edit comes before the message it changes.
    for raw in &res.chunk {
        // Read as a sync event: the room is known, and some servers leave out `room_id`.
        let Ok(AnySyncTimelineEvent::MessageLike(ev)) = raw.deserialize_as_unchecked::<AnySyncTimelineEvent>() else { continue };
        match ev {
            AnySyncMessageLikeEvent::RoomEncrypted(_) => encrypted = true,
            AnySyncMessageLikeEvent::Reaction(SyncMessageLikeEvent::Original(r)) => {
                reactions.push(timeline::Reaction { event_id: r.event_id, target: r.content.relates_to.event_id, key: r.content.relates_to.key, sender: r.sender });
            }
            AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(m)) => match timeline::parse(&m.content) {
                timeline::Parsed::Edit { target, body } => {
                    edits.entry((target, m.sender)).or_insert(body);
                }
                timeline::Parsed::New { body, reply_to, media, thread, pills, .. } => {
                    let (sender_name, sender_avatar) = people.get(&m.sender).cloned().unwrap_or_default();
                    let edited = edits.remove(&(m.event_id.clone(), m.sender.clone()));
                    out.push(timeline::HistoryItem {
                        bot: false,
                        edited: edited.is_some(),
                        body: edited.unwrap_or(body),
                        event_id: m.event_id,
                        sender: m.sender,
                        sender_name,
                        sender_avatar,
                        ts: m.origin_server_ts,
                        reply_to,
                        media,
                        notice: false,
                        member: None,
                        thread,
                        pills,
                        shield: None,
                        details: Vec::new(),
                        dev_only: false,
                        poll: None,
                    });
                }
            },
            _ => {}
        }
    }
    out.reverse();
    Ok((out, reactions, encrypted))
}

#[cfg(test)]
mod avatar_tests {
    #[test]
    fn avatars_lose_everything_but_the_picture() {
        // A PNG with a text chunk (as a character card has) after the header.
        let img = image::RgbImage::from_fn(40, 30, |x, _| image::Rgb([x as u8 * 5, 10, 200]));
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let mut png = png.into_inner();
        let mut chunk = Vec::new();
        let body = b"chara\0SECRET CARD TEXT";
        chunk.extend_from_slice(&(body.len() as u32).to_be_bytes());
        chunk.extend_from_slice(b"tEXt");
        chunk.extend_from_slice(body);
        chunk.extend_from_slice(&[0, 0, 0, 0]);
        png.splice(33..33, chunk);
        let (mime, out) = super::clean_avatar(png).unwrap();
        assert_eq!(mime, mime_guess::mime::IMAGE_JPEG);
        assert!(!out.windows(6).any(|w| w == b"SECRET"));
        let back = image::load_from_memory(&out).unwrap();
        assert_eq!((back.width(), back.height()), (40, 30));
    }
}

#[cfg(test)]
mod secure_room_tests {
    use super::*;

    fn new(secure: crate::secure::Kind) -> NewRoom {
        NewRoom { name: "Leak planning".into(), topic: "Thursday".into(), public: false, alias: String::new(), encrypted: true, invite: Vec::new(), secure, direct: false, space: false }
    }

    /// A hidden name and topic never reach the server in plain text, and
    /// the room says for good what it is.
    #[test]
    fn secure_rooms_are_made_as_they_say() {
        let k = crate::secure::Kind { pq: true, hidden_state: true };
        let req = create_request(new(k)).unwrap();
        assert!(req.name.is_none() && req.topic.is_none(), "name or topic in plain text");
        let create: serde_json::Value = serde_json::from_str(req.creation_content.as_ref().unwrap().json().get()).unwrap();
        assert_eq!(create[crate::secure::CREATE_KEY]["pq"], true);
        assert_eq!(create[crate::secure::CREATE_KEY]["state"], true);
        let enc: serde_json::Value = serde_json::from_str(req.initial_state[0].json().get()).unwrap();
        assert_eq!(enc["type"], "m.room.encryption");
        assert_eq!(enc["content"]["io.element.msc4362.encrypt_state_events"], true);
        assert_eq!(enc["content"]["algorithm"], "m.megolm.v1.aes-sha2");
        // Only the lock: the name and topic go as usual.
        let req = create_request(new(crate::secure::Kind { pq: true, hidden_state: false })).unwrap();
        assert_eq!(req.name.as_deref(), Some("Leak planning"));
        let enc: serde_json::Value = serde_json::from_str(req.initial_state[0].json().get()).unwrap();
        assert!(enc["content"].get("io.element.msc4362.encrypt_state_events").is_none());
        // Never public or unencrypted.
        assert!(create_request(NewRoom { public: true, ..new(k) }).is_err());
        assert!(create_request(NewRoom { encrypted: false, ..new(k) }).is_err());
        // An ordinary room says nothing of it.
        assert!(create_request(new(Default::default())).unwrap().creation_content.is_none());
    }

    /// A private room asked for without encryption isn't made with a preset
    /// servers encrypt by default, but is still invite-only and unlisted.
    #[test]
    fn unencrypted_private_rooms_stay_unencrypted() {
        let req = create_request(NewRoom { encrypted: false, ..new(Default::default()) }).unwrap();
        assert!(matches!(req.preset, Some(RoomPreset::PublicChat)));
        assert!(matches!(req.visibility, Visibility::Private));
        let states: Vec<serde_json::Value> = req.initial_state.iter().map(|e| serde_json::from_str(e.json().get()).unwrap()).collect();
        assert!(states.iter().any(|e| e["type"] == "m.room.join_rules" && e["content"]["join_rule"] == "invite"));
        assert!(!states.iter().any(|e| e["type"] == "m.room.encryption"));
        // Encrypted ones are made as before.
        let req = create_request(new(Default::default())).unwrap();
        assert!(matches!(req.preset, Some(RoomPreset::PrivateChat)));
    }

    /// A direct message needs no name, is with exactly one person, and is
    /// marked as one.
    #[test]
    fn direct_messages() {
        let friend: OwnedUserId = "@friend:localhost".try_into().unwrap();
        let dm = NewRoom { name: String::new(), topic: String::new(), invite: vec![friend.clone()], direct: true, ..new(Default::default()) };
        let req = create_request(dm).unwrap();
        assert!(req.is_direct);
        assert!(req.name.is_none());
        assert_eq!(req.invite, vec![friend.clone()]);
        assert!(matches!(req.preset, Some(RoomPreset::TrustedPrivateChat)));
        let enc: serde_json::Value = serde_json::from_str(req.initial_state[0].json().get()).unwrap();
        assert_eq!(enc["type"], "m.room.encryption");
        assert!(create_request(NewRoom { name: String::new(), invite: Vec::new(), direct: true, ..new(Default::default()) }).is_err());
        assert!(create_request(NewRoom { invite: vec![friend.clone(), friend], direct: true, ..new(Default::default()) }).is_err());
        // A room still needs its name.
        assert!(create_request(NewRoom { name: String::new(), ..new(Default::default()) }).is_err());
        // A space: its type in the creation content, never encrypted.
        let sp = create_request(NewRoom { encrypted: false, space: true, ..new(Default::default()) }).unwrap();
        assert_eq!(serde_json::to_value(&sp.creation_content).unwrap()["type"], "m.space");
        assert!(create_request(NewRoom { space: true, ..new(Default::default()) }).is_err(), "an encrypted space");
    }
}
