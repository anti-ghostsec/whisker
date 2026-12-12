//! App preferences that are needed before any vault is unlocked (theme,
//! auto-lock) or are about this device. Stored in plain JSON, so nothing here
//! may say who you are, which accounts you have, or who you talk to or hide
//! (filters live in the vault); everything else lives in the vault.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    Dark,
    Light,
    System,
}

impl Theme {
    pub fn index(self) -> i32 {
        match self {
            Self::Dark => 0,
            Self::Light => 1,
            Self::System => 2,
        }
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Light,
            2 => Self::System,
            _ => Self::Dark,
        }
    }
}

/// Choices offered by the auto-lock dropdown, in minutes (0 = never).
pub const AUTO_LOCK_MINUTES: [u64; 4] = [0, 5, 15, 60];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub theme: Theme,
    /// New installs lock after 15 idle minutes (settings saved before
    /// keep their choice).
    #[serde(default = "default_auto_lock")]
    pub auto_lock_minutes: u64,
    /// Show joins, leaves, renames and other room events in the timeline.
    #[serde(default)]
    pub show_events: bool,
    /// Room events in full: each value they changed, and the events with
    /// no sentence of their own.
    #[serde(default)]
    pub developer_mode: bool,
    /// Show events other apps don't (made-up event types, messages that
    /// don't read as messages): they can carry text no one else sees.
    #[serde(default)]
    pub show_hidden: bool,
    /// Fold bot and server notices (m.notice) to their first line.
    #[serde(default)]
    pub collapse_notices: bool,
    /// Messages' checkboxes shown only on the message tapped (and ticked ones).
    #[serde(default)]
    pub boxes_on_tap: bool,
    /// Grey counts of unread messages in rooms that don't notify.
    #[serde(default = "yes")]
    pub quiet_counts: bool,
    /// Android: let screenshots, screen recording and the recent-apps
    /// picture show Whisker (off: the screen stays blank in all of them).
    #[serde(default)]
    pub allow_screenshots: bool,
    /// Times shown in UTC instead of this device's time zone, so a
    /// screenshot doesn't tell where you are. On by default.
    #[serde(default = "yes")]
    pub utc_times: bool,
    /// Android: the apps (package names) files may go to, when shared or
    /// opened elsewhere. Empty: any app that takes files.
    #[serde(default)]
    pub share_apps: Vec<String>,
    /// Typst: `/typst …` sends it typeset as a picture, and ```typst code
    /// blocks in messages are shown typeset. Off by default.
    #[serde(default)]
    pub typst: bool,
    /// Forwarding an encrypted file as the account that has it, into an
    /// encrypted room, sends the same file and key (at once, as other apps
    /// do) instead of a fresh copy. Off by default: someone in both rooms
    /// can tell it's the same file.
    #[serde(default)]
    pub forward_as_is: bool,
    /// Forwarding a message, or sharing something into Whisker, asks
    /// "Send here?" for the room picked before it goes: a mistapped room
    /// doesn't get it. On by default.
    #[serde(default = "yes")]
    pub forward_confirm: bool,
    /// Accounts with the same name on two servers (a main account and its
    /// backup), signed in here in the same vault, copy each other's room
    /// keys on this device, so each can read what the other can. Off by
    /// default.
    #[serde(default)]
    pub twin_keys: bool,
    /// Looks for a newer Whisker once a day and installs it (phones: says
    /// so, and Android asks before installing). On by default.
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// Notifications: 0 off, 1 just "New message", 2 sender and room, 3 with text.
    #[serde(default = "two")]
    pub notify_level: i32,
    /// Who can read messages you send: 0 every device, 1 devices signed by
    /// their owner, 2 only devices you've verified (see
    /// `AccountManager::set_key_sharing`).
    #[serde(default = "one")]
    pub key_sharing: i32,
    /// Most megabytes each account's media cache holds (in memory while
    /// unlocked; see `AccountManager::set_media_cache_limit`).
    #[serde(default = "media_cache_mb")]
    pub media_cache_mb: i32,
    /// Keep the media cache in the vault between unlocks (off: memory only).
    #[serde(default)]
    pub media_in_vault: bool,
    /// Tell others when you're typing (off: it's metadata the server sees).
    #[serde(default)]
    pub send_typing: bool,
    /// Read receipts everyone can see, in every room (off: only you know
    /// what you've read, unless turned on for someone in their profile).
    #[serde(default)]
    pub send_reads: bool,
    /// The file picker (Android) as a grid of pictures (true) or a list,
    /// as last picked; unset, it goes by what's in the folder.
    #[serde(default)]
    pub picker_grid: Option<bool>,
    /// The microphone button for recording voice messages.
    #[serde(default = "yes")]
    pub voice_messages: bool,
    /// Videos take a bigger space in the chat (twice as wide).
    #[serde(default)]
    pub large_videos: bool,
    /// Voice calls: the Call button, and ringing when someone calls.
    #[serde(default)]
    pub voice_calls: bool,
    /// In calls, the voice is changed before it leaves this device.
    #[serde(default = "yes")]
    pub change_voice: bool,
    /// Red lines under misspelled words in the composer, with suggestions
    /// on right-click.
    #[serde(default = "yes")]
    pub spell_check: bool,
    /// Plain typos fixed as a message is sent ("teh" → "the"; see
    /// writing.rs).
    #[serde(default = "yes")]
    pub light_fixes: bool,
    /// Wording that tells people apart made the same for everyone as a
    /// message is sent ("y'all" → "you all"; see writing.rs).
    #[serde(default)]
    pub unify_writing: bool,
    /// Message menu entries turned off (see `Prefs.menu-*` in the UI).
    #[serde(default)]
    pub menu_hidden: std::collections::BTreeSet<String>,
    /// Attachments hidden by server or person, as older versions kept
    /// them here: moved into the first vault unlocked, then emptied (they
    /// name people and servers, which this file mustn't).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media_rules: Vec<crate::filters::MediaRule>,
    /// What to send to clear a room's messages (moderators): it opens the
    /// confirmation instead of being posted.
    #[serde(default = "clear_command")]
    pub clear_command: String,
    /// When sending a video's link, upload a preview frame made from it,
    /// so other apps show a picture (the video itself isn't uploaded).
    #[serde(default = "yes")]
    pub link_posters: bool,
    /// The quiet line about a room's encryption resting on elliptic
    /// curves alone.
    #[serde(default = "yes")]
    pub security_notes: bool,
    /// Previews of web links in messages: 0 off, 1 a tap loads each one,
    /// 2 load them all (each site sees a request from you or your proxy).
    #[serde(default = "one")]
    pub link_previews: i32,
    /// The Invidious server YouTube previews and videos come through, as
    /// typed ("" for none: previews from YouTube, videos in the browser).
    #[serde(default)]
    pub invidious: String,
    /// Sound level for videos and audio, 1–100.
    #[serde(default = "hundred")]
    pub volume: i32,
    /// The room list folded away (desktop).
    #[serde(default)]
    pub rooms_hidden: bool,
    /// When your server can't get a file from another server, ask that
    /// server directly. Off: it would see your IP (unless you use a proxy).
    #[serde(default)]
    pub ask_file_servers: bool,
    /// When nobody else can give a file (its server shut down), ask a few
    /// other servers in its room for their copy. Off: they'd see your IP.
    #[serde(default)]
    pub ask_room_servers: bool,
    /// How files are prepared before upload.
    #[serde(default)]
    pub upload: whisker_core::upload::UploadOptions,
}

fn clear_command() -> String {
    "/clear".into()
}

fn yes() -> bool {
    true
}

fn media_cache_mb() -> i32 {
    400
}

fn hundred() -> i32 {
    100
}

fn one() -> i32 {
    1
}

fn two() -> i32 {
    2
}

fn default_auto_lock() -> u64 {
    15
}

impl Default for AppSettings {
    fn default() -> Self {
        serde_json::from_str("{}").expect("defaults")
    }
}

impl AppSettings {
    fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("settings.json")
    }

    pub fn load(data_dir: &Path) -> Self {
        std::fs::read(Self::path(data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Written beside the old file and then moved over it, so a crash
    /// mid-write leaves the old settings, not a broken file that would
    /// load as all defaults (auto-update back on, filters gone).
    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::path(data_dir);
        let tmp = data_dir.join("settings.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        // It names choices (auto-lock, proxies on or off) others needn't see.
        whisker_core::vault::owner_only(&tmp, false);
        std::fs::rename(&tmp, &path)
    }

    pub fn auto_lock_index(&self) -> i32 {
        AUTO_LOCK_MINUTES.iter().position(|m| *m == self.auto_lock_minutes).unwrap_or(0) as i32
    }
}

/// Shown on the settings page. Kept honest: say what is *not* protected too.
pub const ENCRYPTION_SUMMARY: &str = "\
On this device
• Encrypted: the vault (logins, access tokens, tags, nicknames, proxies, filters, stickers, AI settings and API keys), \
using Argon2id and XChaCha20-Poly1305. Each account's message store and encryption keys are also \
encrypted, with a random key kept in the vault.
• Not encrypted: settings.json (theme, auto-lock, the Invidious server, which apps get shared files, and other display \
and privacy choices). The data folder also shows how many vault files and account folders exist, so a hidden vault \
hides who your alts are, not that you have some.
• While unlocked, messages are in memory in readable form. On Linux the running stores and played videos and sounds are \
kept in memory; on Android and Windows they're in Whisker's own folder on disk until you lock (the stores encrypted, \
played media not). Locking wipes them and forgets the rooms' keys.

Between you and the server
• Connections use TLS, except to a server on this device (localhost) or a .onion address, which Tor already encrypts. \
With a proxy (e.g. Tor) the server doesn't see your IP address.
• Rooms that have encryption turned on are end-to-end encrypted, so the server can't read them. \
Rooms without it (most public rooms) can be read by every server in them.
• Servers always see metadata: which rooms you're in, who you talk to and when, display names \
and avatars.
• Whisker doesn't send public read receipts (unless you turn on “Let others see what I've read”, or turn them on for someone on their profile, and then only in chats with nobody else), and sends typing notifications only if you turn them on.
• Verify your Whisker login from another session (or with emoji) so other people see it as verified; until then it shows as unverified.

Other things Whisker contacts
• Files come through your own server. Only with “Ask a file's own server” on does Whisker ask other servers directly \
(for a file, or for a room list your server can't get), and with “Ask other servers in the room for copies” on, a few \
servers in the room. They then see your IP address unless the account uses a proxy.
• Link previews: each site linked (or your proxy) gets a request from you, when you tap a preview or, if set to load all, \
for every link. YouTube is only asked through your Invidious server, never directly.
• Updates: once a day (unless turned off) Whisker asks GitHub whether there's a newer version, through an account's \
proxy when one has one; otherwise GitHub sees your IP address.
• Calls go through your server's relay, so the relay sees your IP address (the other person doesn't). An account that \
uses a proxy doesn't call, since call sound can't go through it.

AI accounts
• An AI account reads messages like any member, including in encrypted rooms it's been invited to, \
and sends the recent conversation to whatever AI API you connected it to (over TLS if the address is \
https). Use a local server (Ollama, llama.cpp, LM Studio) to keep it on your own machine. It shows it's typing while it \
writes, whatever your typing setting.";
