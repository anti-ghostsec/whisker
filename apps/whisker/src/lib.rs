//! Whisker GUI. The Slint UI runs on the main thread; all Matrix work runs
//! on a tokio runtime and pushes results back with `invoke_from_event_loop`.
#![recursion_limit = "256"]

mod agent_form;
mod autocorrect;
mod emoji;
mod filters;
mod notify;
#[cfg(target_os = "android")]
mod droid;
#[cfg(target_os = "android")]
mod native_box;
#[cfg(target_os = "android")]
mod file_apps;
#[cfg(target_os = "android")]
mod picker;
#[cfg(any(target_os = "linux", target_os = "android", windows))]
#[cfg_attr(target_os = "android", path = "android_player.rs")]
mod player;
#[cfg(windows)]
mod win_sound;
#[cfg(not(target_os = "android"))]
#[doc(hidden)]
pub mod select;
mod format;
mod settings;
pub mod share;
mod spaces;
mod spell;
mod spell_marks;
mod typeset;
mod ui;
mod voice;
mod writing;
mod marks;
mod find;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod call;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod call_audio;

use anyhow::Result;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedMxcUri, OwnedRoomId, OwnedUserId, UInt};
use settings::{AUTO_LOCK_MINUTES, AppSettings, ENCRYPTION_SUMMARY, Theme};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel, Weak};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use ui::{MsgRow, PixelCache, Pixels, initial_hue, s};
use whisker_agent::{Detected, Llm, agents_in, save_agents};
use whisker_core::files::{self, FileLink};
use whisker_core::stickers::{self, Sticker};
use whisker_core::timeline::{self, HistoryItem, MediaKind};
use whisker_core::{AccountId, AccountKind, AccountManager, AccountSummary, ClientEvent, LoginRequest, ModAction, VaultId};

slint::include_modules!();

/// Messages kept per room while it isn't open.
const KEEP_PER_ROOM: usize = 1000;
/// Rooms left whose decoded pictures stay in memory (see `Ctl::let_go`).
const PICTURES_KEPT_FOR: usize = 3;
/// The open room keeps everything scrolled back to (up to this many).
const KEEP_OPEN_ROOM: usize = 50_000;
/// After loading older messages fails (a server in the room down, say),
/// scrolling up waits this long before asking again.
const OLDER_RETRY: Duration = Duration::from_secs(30);
const PAGE: u32 = 50;
const REPLY_RETRY: Duration = Duration::from_secs(60);
/// How far back a click on a reply looks for the message it answers
/// (pages of [`GO_BACK_PAGE`]), and the last read message (times
/// `fetch_older`, each up to 20 pages).
const JUMP_LOOKS: usize = 10;
/// The most pages of history "Go to" (from the room's files) goes back
/// through, [`GO_BACK_PAGE`] events each.
const GO_BACK_PAGES: usize = 500;
/// Messages asked for at a time when going back to one far up.
const GO_BACK_PAGE: u32 = 200;

/// The video or sound playing was opened from the room's files, so it's
/// shown big (there's no message on screen to play it in), and stopped
/// when the big view is closed.
pub(crate) static PLAY_BIG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long the video or sound being started runs, as its message says:
/// (event id, seconds), for when the file itself doesn't say.
static LENGTH_HINT: Mutex<Option<(String, f64)>> = Mutex::new(None);

pub(crate) fn length_hint(id: &str) -> Option<f64> {
    LENGTH_HINT.lock().unwrap().as_ref().filter(|(i, _)| i == id).map(|(_, s)| *s).filter(|s| *s > 0.0)
}
/// Opening a room draws this many of its newest messages at once, then the
/// rest a few at a time, so a long room doesn't hold up the window.
const ROWS_FIRST: usize = 20;
const ROWS_STEP: usize = 15;
/// Most rows of a room drawn at once. Every drawn row costs time on each
/// scroll step, pointer move and frame (Slint goes through them all), so a
/// room scrolled days back with thousands drawn crawled; the rest stay
/// loaded and are drawn as they're scrolled to (see [`Win`]).
const WINDOW: usize = 200;
/// Rows brought in at a time when scrolling past either end of the window.
const WINDOW_STEP: usize = 60;
const AVATAR_PX: u32 = 96;
/// The `site` of a message's card when it's its Typst, typeset.
const TYPST_CARD: &str = "Typst";
/// Animated pictures bigger than this show still (playing them means
/// downloading and decoding every frame).
const MAX_ANIMATION_BYTES: u64 = 20 * 1024 * 1024;
/// Biggest linked picture fetched to learn its size before sending.
const MAX_LINKED_PICTURE_BYTES: u64 = 50 * 1024 * 1024;
/// Biggest video without a poster frame that's fetched to make one.
const MAX_POSTER_VIDEO_BYTES: u64 = 200 * 1024 * 1024;

type RoomKey = (AccountId, OwnedRoomId);

/// The files found so far in the room whose panel is open, newest first.
struct RoomFiles {
    key: RoomKey,
    /// The words typed in the list's filter (folded; empty: everything).
    words: Vec<String>,
    /// Counts filters typed: a look further back for an older one stops.
    filter_gen: u64,
    items: Vec<HistoryItem>,
    /// Small square previews of its pictures and videos, for the grid
    /// (`None`: there's none to be had).
    thumbs: HashMap<OwnedEventId, Option<ui::Pixels>>,
    /// Where to look further back (`None` once the start is reached).
    token: Option<String>,
    /// Whether the server has been asked yet (before that, `token` is no answer).
    asked: bool,
    /// The page each tab (Media, Files, Links) is on, 0 the newest.
    page: [usize; FILE_TABS],
    /// The files on those pages: only their previews are kept.
    on_page: HashSet<OwnedEventId>,
    /// The pages of history looked through, newest first (up to
    /// [`WALKED_PAGES`]): "Go to" a file far back takes them from here
    /// instead of asking the server for each one again.
    walked: Vec<timeline::Page>,
}

/// How many pages of history the files search keeps for "Go to".
const WALKED_PAGES: usize = 400;

/// Which of the files search's pages (`walked`, newest first) reach from
/// the oldest loaded message (`list`, oldest first) back to `target`.
fn walked_span(walked: &[timeline::Page], list: &[HistoryItem], target: &OwnedEventId) -> Option<(usize, usize)> {
    let to = walked.iter().position(|p| p.items.iter().any(|m| &m.event_id == target))?;
    let at: HashMap<&OwnedEventId, usize> = walked[..=to].iter().enumerate().flat_map(|(i, p)| p.items.iter().map(move |m| (&m.event_id, i))).collect();
    // The oldest message here that the search saw too: the pages from its
    // one back carry on from it without a gap.
    let from = list.iter().find_map(|m| at.get(&m.event_id).copied())?;
    Some((from, to))
}

/// Whether a room file shows in the files list (one hidden in Settings →
/// Filters doesn't).
fn file_listed(m: &HistoryItem) -> bool {
    match m.media.as_ref() {
        Some(x) if !x.linked => !filters::hides(&m.sender, x),
        _ => !m.notice && !m.is_hidden_event() && !format::links(&m.body).is_empty(),
    }
}

/// Which tab a file is listed under: 0 Media (pictures and videos), 1 Files,
/// 2 Links (messages with web links).
fn file_tab(m: &HistoryItem) -> usize {
    match m.media.as_ref() {
        Some(x) if !x.linked => usize::from(!matches!(x.kind, MediaKind::Image | MediaKind::Video)),
        _ => 2,
    }
}

impl RoomFiles {
    /// Whether `m` is listed under `tab` (and matches the filter).
    fn lists(&self, m: &HistoryItem, tab: usize) -> bool {
        file_listed(m) && file_tab(m) == tab && find::hit(&self.words, m)
    }
}

/// How many tabs the file list has.
const FILE_TABS: usize = 3;

/// Files to a page, on each tab.
const FILES_PAGE: [usize; FILE_TABS] = [24, 30, 24];

/// Files gathered per "Older" past what's loaded: stops after this many new ones, or
const FILES_PER_LOOK: usize = 30;
/// this many pages of history (one request of [`PAGE`] events each, one at a time).
const FILES_PAGES_PER_LOOK: usize = 6;
/// How far an "Older" press for a tab whose next page isn't loaded looks
/// (pages of history): links are sparse, and a short look only topped up
/// the page already shown, so Older seemed never to turn the page.
const FILES_PAGES_PER_TURN: usize = 40;
/// Pages of history the files filter looks through at most per filter
/// typed (20,000 events).
const FILES_FILTER_PAGES: usize = 400;
/// A character card and its PNG picture (if it came in one).
type CardAndPicture = (whisker_agent::card::Card, Option<Vec<u8>>);

#[derive(Default)]
struct State {
    /// Rooms whose note about elliptic curves was put away (this run).
    ecc_hidden: HashSet<RoomKey>,
    /// Accounts whose "this device isn't verified" line was put away.
    device_note_hidden: HashSet<AccountId>,
    /// A newer Whisker that was found, waiting to be installed.
    update: Option<whisker_core::update::Update>,
    account: Option<AccountId>,
    room: Option<OwnedRoomId>,
    /// A room looked at before joining (it's `room` while shown), and
    /// where to go back to: Explore, or the room open before.
    preview: Option<(whisker_core::rooms::Preview, PreviewFrom)>,
    tag_filter: Option<String>,
    room_search: String,
    /// Find in chat's own look back through the open room's history.
    find_walk: Option<find::FindWalk>,
    /// New logins go here: the vault unlocked or created most recently.
    active_vault: Option<VaultId>,
    messages: HashMap<RoomKey, Vec<HistoryItem>>,
    /// Pagination token for older history, per room (None: reached the start).
    older: HashMap<RoomKey, Option<String>>,
    /// When loading a room's older messages last failed.
    older_failed: HashMap<RoomKey, Instant>,
    /// The room panel's file list.
    files: Option<RoomFiles>,
    /// Why the last look for files stopped short, until it's shown.
    files_failed: Option<String>,
    /// While a room is opening: how many of its newest rows are drawn so far.
    row_limit: Option<usize>,
    /// Which of each room's loaded rows are drawn (see [`Win`]).
    window: HashMap<RoomKey, Win>,
    /// Where you'd read the open room up to when you opened it (your own
    /// newest read receipt, before opening it marked it read): the message
    /// and its time.
    last_read: HashMap<RoomKey, (OwnedEventId, Option<MilliSecondsSinceUnixEpoch>)>,
    /// The window is being moved (one move at a time).
    window_moving: bool,
    /// The next drawing keeps what's read in place counted from the top
    /// (rows going or coming at the bottom), not from the end.
    anchor_top: bool,
    /// Messages replied to that aren't loaded, fetched on their own: sender
    /// and text (`None`: being fetched, or it couldn't be).
    reply_cache: HashMap<OwnedEventId, Option<(String, String)>>,
    /// Replied-to messages that couldn't be fetched, and when: tried again
    /// after [`REPLY_RETRY`] (a server may have been down).
    reply_failed: HashMap<OwnedEventId, Instant>,
    /// Counts "Go to" walks back through a room: a newer one stops the last.
    going_back: u64,
    /// Emoji reactions seen in each opened room.
    reactions: HashMap<RoomKey, Vec<timeline::Reaction>>,
    /// Poll votes (and ends) seen in each opened room.
    votes: HashMap<RoomKey, Vec<whisker_core::polls::Vote>>,
    /// The message the "Forward to…" dialog is for.
    forwarding: Option<(RoomKey, OwnedEventId)>,
    /// The account that sends it (any signed-in one).
    forward_account: Option<AccountId>,
    /// Files and text shared from other apps, not sent yet, and the account
    /// picked to send them.
    sharing: Vec<share::Shared>,
    share_account: Option<AccountId>,
    /// The rooms each space lists (from the server), with when they were fetched.
    space_rooms: HashMap<RoomKey, (Instant, Vec<timeline::SpaceRoom>)>,
    /// Rooms whose undecryptable messages are about to be fetched again.
    redecrypting: HashSet<RoomKey>,
    /// Running agents, by the account they speak as.
    agents: HashMap<AccountId, JoinHandle<()>>,
    last_activity: Option<Instant>,
    refresh_pending: bool,
    synced: HashSet<AccountId>,
    /// Every open account's user id, to tell at once whether a message is
    /// from one of yours (kept up to date by `refresh_accounts_only`).
    own_ids: HashSet<String>,
    /// Accounts whose count by their picture may be out of date (synced
    /// since it was counted); see `refresh_account_counts`.
    counts_stale: HashSet<AccountId>,
    /// A recount of other accounts is due shortly.
    counts_pending: bool,
    /// The rooms last left, oldest first (see `Ctl::let_go`).
    left_rooms: std::collections::VecDeque<RoomKey>,
    /// Accounts whose last sync couldn't reach their server.
    offline: HashSet<AccountId>,
    /// A sign-up step waiting for the person: where the answer goes, the
    /// server's page for it (if it's done there), and whether the account
    /// being made uses a proxy (then that page is copied, not opened).
    signup: Option<(tokio::sync::oneshot::Sender<whisker_core::SignupAnswer>, String, bool)>,
    detected: HashMap<AccountId, Detected>,
    /// The last notification shown per room, so a new one replaces it.
    notified: HashMap<RoomKey, (u32, Instant)>,
    /// Who's typing, per room.
    typing: HashMap<RoomKey, Vec<OwnedUserId>>,
    /// When we last told the server we're typing (it times out after a few seconds).
    typing_sent: Option<(RoomKey, Instant)>,
    /// Room members for @-suggestions: (when fetched, (user, name)).
    members_cache: HashMap<RoomKey, (Instant, Vec<(OwnedUserId, String)>)>,
    /// The draft as last typed, and the people picked from @-suggestions.
    draft: String,
    mentions: Vec<(String, OwnedUserId)>,
    /// You picked the account yourself (so it isn't switched for you when
    /// the top account finishes loading after unlock).
    account_chosen: bool,
    /// The thread open in the side panel (its first message), in the open room.
    thread: Option<OwnedEventId>,
    /// Spaces shown folded (their rooms hidden), per account.
    closed_spaces: HashSet<OwnedRoomId>,
    /// The room list as last shown, for working out where a dragged room
    /// was dropped.
    room_shapes: Vec<RoomShape>,
    /// Character cards imported (or removed: `None`) on an AI's settings
    /// page but not saved yet, with their PNG picture.
    pending_cards: HashMap<AccountId, Option<CardAndPicture>>,
    reply_to: Option<OwnedEventId>,
    /// Files picked to send with the next message (its text is their
    /// caption), in the open room.
    pending_files: Vec<PathBuf>,
    /// The open account's stickers, with the vault they're kept in. Only
    /// that vault's: an account in another vault (a hidden alt, say) sending
    /// a file this one uploaded would link the two.
    stickers: Vec<(VaultId, Sticker)>,
    /// The open account's custom emoji (plain files), likewise.
    emoji: Vec<(VaultId, Sticker)>,
    /// Every unlocked vault's stickers and emoji.
    vault_stickers: HashMap<VaultId, (Vec<Sticker>, Vec<Sticker>)>,
    /// Each open vault's Filters rules (see `filters`).
    vault_rules: HashMap<VaultId, Vec<filters::MediaRule>>,
    /// The vault each signed-in account is kept in.
    account_vaults: HashMap<AccountId, VaultId>,
    /// Keyfiles picked for each passphrase box ("unlock", "hidden", "old",
    /// "new"), forgotten once used.
    keyfiles: HashMap<String, Vec<PathBuf>>,
    /// Whose profile card is open, and from which room.
    profile_user: Option<(RoomKey, OwnedUserId)>,
    /// The vaults last listed in settings, in order, with their names.
    vault_names: Vec<(VaultId, String)>,
    /// The vault `stickers` and `emoji` are from now.
    sticker_vault: Option<VaultId>,
    /// The save dialog is saving a custom emoji, not a sticker.
    sticker_as_emoji: bool,
    /// The picture being saved as a sticker, while its name is asked.
    sticker_from: Option<timeline::Media>,
    /// Stickers' pictures, small (`None`: couldn't be loaded).
    sticker_pics: HashMap<String, Option<Pixels>>,
    /// When a sticker's or emoji's picture last failed to come (by the
    /// same key as `sticker_pics`): asked for again a minute later, not
    /// marked as coming for good.
    sticker_failed_at: HashMap<String, Instant>,
    /// Custom emoji whose file was checked to be on the server this run.
    emoji_checked: HashSet<String>,
    editing: Option<OwnedEventId>,
    /// Messages ticked in the open room, to delete together.
    checked: HashSet<OwnedEventId>,
    /// Each unlocked account's bookmarks (with marks of taken-away ones).
    bookmarks: HashMap<AccountId, Vec<whisker_core::bookmarks::Bookmark>>,
    /// Accounts whose bookmarks stay on this device (it doesn't have the
    /// account's identity to seal them with).
    bookmarks_local: HashSet<AccountId>,
    /// How each unlocked account's messages are evened out (from its vault).
    writing: HashMap<AccountId, writing::AccountWriting>,
    /// Each unlocked vault's own word list (Settings → Spelling), as written.
    own_words: HashMap<VaultId, String>,
    /// What the servers said about files linked in messages (`None`: they
    /// couldn't say), by address.
    linked: HashMap<OwnedMxcUri, Option<files::LinkedFile>>,
    /// Previews whose server didn't answer: how many times tried.
    picture_tries: HashMap<OwnedEventId, u8>,
    /// Pictures that downloaded but couldn't be read (a kind Whisker can't
    /// show, or too big): a click opens the viewer, which says why or shows
    /// a smaller copy, rather than fetching the same file again.
    picture_unreadable: HashSet<OwnedEventId>,
    /// Why a preview couldn't be loaded, as said under it.
    picture_errors: HashMap<OwnedEventId, String>,
    /// When each failed preview gave up, so it's tried again on its own
    /// later (a server that was down when it was shown is often back).
    picture_failed_at: HashMap<OwnedEventId, Instant>,
    /// Decoded image previews, by event.
    pictures: HashMap<OwnedEventId, Option<Pixels>>,
    /// Previews of web links (YouTube and others), by event.
    link_cards: HashMap<OwnedEventId, ui::LinkCard>,
    /// Read receipts per room, worked out when they change (it reads every
    /// member's receipt, too slow to redo on every redraw).
    marks: HashMap<RoomKey, Vec<timeline::ReadMark>>,
    /// Rooms whose receipts are being worked out again.
    marks_pending: HashSet<RoomKey>,
    /// Animated pictures (GIF, WebP): their frames and ms per frame.
    animations: HashMap<OwnedEventId, ui::Frames>,
    /// Whether each account has verified each person it sees messages from
    /// (see [`ui::Trust`]), looked up once and kept.
    trust: HashMap<(AccountId, OwnedUserId), ui::Trust>,
    /// Rooms marked read locally: the server's unread count at that moment.
    /// The badge stays hidden until the server reports a different count.
    cleared: HashMap<RoomKey, u64>,
    /// The first vault opened since the last lock. Accounts in vaults opened
    /// after it (hidden ones) never put names in notifications.
    main_vault: Option<VaultId>,
    /// Messages from others that arrived in rooms that weren't open, since
    /// each was last read. The server's count only has the ones your push
    /// rules alert for, so rooms set to mentions only never showed new
    /// messages.
    fresh: HashMap<RoomKey, HashSet<OwnedEventId>>,
    /// Room keys waiting to be copied to a twin account: (from, to) → rooms
    /// (`None`: every room they share). Gathered for a moment, since keys
    /// come in bursts.
    twin_queue: HashMap<(AccountId, AccountId), Option<HashSet<OwnedRoomId>>>,
    /// The verification on screen: (account, other user, flow id).
    verifying: Option<(AccountId, OwnedUserId, String)>,
    /// Public room directory: (server, query, next page token, results).
    explore: (String, String, Option<String>, Vec<timeline::PublicRoom>),
}

#[derive(Clone)]
struct Ctl {
    rt: tokio::runtime::Handle,
    mgr: AccountManager,
    ui: Weak<AppWindow>,
    st: Arc<Mutex<State>>,
    settings: Arc<Mutex<AppSettings>>,
    /// Settings saves asked for since the one under way began (0: none
    /// under way); see `save_settings`.
    saving: Arc<std::sync::atomic::AtomicU32>,
    /// Decoded avatar thumbnails (None: failed). Memory only.
    avatars: PixelCache,
    /// Avatars whose download failed: how many times, for the wait before
    /// the next try.
    avatar_tries: Arc<Mutex<HashMap<OwnedMxcUri, u8>>>,
    loading: Arc<Mutex<HashSet<String>>>,
    /// How many times the app has been locked: work started before a lock
    /// compares it, and drops what it fetched if it has changed.
    locks: Arc<std::sync::atomic::AtomicU64>,
    /// Woken by the ✕ next to "Downloading…": the downloads going on stop.
    cancel: Arc<tokio::sync::Notify>,
    /// Downloads going on that the ✕ can stop.
    downloading: Arc<std::sync::atomic::AtomicUsize>,
    /// Bumped by the ✕ next to "Uploading…": uploads going on stop, and
    /// the files still waiting aren't sent.
    upload_stop: Arc<std::sync::atomic::AtomicU64>,
    /// Woken by that ✕, to stop an upload part way.
    upload_cancel: Arc<tokio::sync::Notify>,
    /// Batches of uploads going on.
    uploading: Arc<std::sync::atomic::AtomicUsize>,
}

/// Times shown in UTC, not this device's time zone (Settings → Privacy):
/// a screenshot then doesn't tell where you are.
pub(crate) static UTC_TIMES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// The zone times are shown in: UTC, or this device's.
fn shown_zone() -> chrono::FixedOffset {
    if UTC_TIMES.load(std::sync::atomic::Ordering::Relaxed) {
        chrono::FixedOffset::east_opt(0).expect("UTC")
    } else {
        *chrono::Local::now().offset()
    }
}

/// `ts` in the zone times are shown in.
fn local(ts: MilliSecondsSinceUnixEpoch) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let ms: i64 = ts.get().into();
    let t = chrono::DateTime::from_timestamp_millis(ms)?;
    Some(if UTC_TIMES.load(std::sync::atomic::Ordering::Relaxed) { t.fixed_offset() } else { t.with_timezone(&chrono::Local).fixed_offset() })
}

/// Today's date where times are shown.
fn today() -> chrono::NaiveDate {
    chrono::Utc::now().with_timezone(&shown_zone()).date_naive()
}

pub(crate) fn fmt_time(ts: MilliSecondsSinceUnixEpoch) -> String {
    local(ts).map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

/// "14:05" today, "Mon" this week, "12 Oct" before that.
fn fmt_when(ts: MilliSecondsSinceUnixEpoch) -> String {
    let Some(t) = local(ts) else { return String::new() };
    match (today() - t.date_naive()).num_days() {
        0 => t.format("%H:%M").to_string(),
        1..=6 => t.format("%a").to_string(),
        _ => t.format("%-d %b").to_string(),
    }
}

/// Whether a message goes in the room panel's file list: a file that was
/// sent (not a link to one, and not a sticker-sized picture in the text).
fn is_listed_file(m: &HistoryItem) -> bool {
    // Hidden ones stay out of the room's file list. Messages with web links
    // are listed too (the Links tab).
    !m.is_hidden_event() && (m.media.as_ref().is_some_and(|x| !x.linked) || (!m.notice && !format::links(&m.body).is_empty()))
}

/// Divider text for a day: "Today", "Yesterday", "Monday 12 October".
fn day_label(ts: MilliSecondsSinceUnixEpoch) -> String {
    let Some(t) = local(ts) else { return String::new() };
    match (today() - t.date_naive()).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => t.format("%A %-d %B %Y").to_string(),
    }
}

/// When a session was last seen: "Today 14:02", "Yesterday 09:15", "3 March 2026".
fn seen_label(ts: MilliSecondsSinceUnixEpoch) -> String {
    let Some(t) = local(ts) else { return String::new() };
    match (today() - t.date_naive()).num_days() {
        0 => t.format("today %H:%M").to_string(),
        1 => t.format("yesterday %H:%M").to_string(),
        _ => t.format("%-d %B %Y").to_string(),
    }
}

/// The React menu's usual few.
fn quick_reactions() -> Vec<QuickReaction> {
    emoji::QUICK
        .iter()
        .zip(emoji::QUICK_LABELS)
        .map(|(e, label)| QuickReaction {
            emoji: s(*e),
            face: s(*e),
            label: s(label),
            icon: emoji::picture(e).and_then(|png| decode(png, 32, 32, false)).map(Image::from_rgba8).unwrap_or_default(),
        })
        .collect()
}

fn split_tags(t: &str) -> Vec<String> {
    t.split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned).collect()
}

fn decode(bytes: &[u8], max_w: u32, max_h: u32, square: bool) -> Option<Pixels> {
    decode_within(bytes, max_w, max_h, square, false).ok()
}

/// How much a picture opened on its own (the viewer) may take to decode:
/// a big photo or a panorama is over [`decode`]'s limits for previews.
#[cfg(not(target_os = "android"))]
const BIG_PICTURE_ALLOC: u64 = 1024 * 1024 * 1024;
#[cfg(target_os = "android")]
const BIG_PICTURE_ALLOC: u64 = 512 * 1024 * 1024;

/// [`decode`], saying why it couldn't; `big`: with the viewer's higher limits.
fn decode_within(bytes: &[u8], max_w: u32, max_h: u32, square: bool, big: bool) -> Result<Pixels, String> {
    // Limits first: a small file can claim a picture of billions of pixels.
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    // Sides up to 65,535 pixels even for previews: long phone screenshots
    // are taller than 16,384, and those were "can't read this kind of
    // picture" (a server that can't make a preview of one sends it whole).
    // The memory limit is what keeps a huge claimed picture out.
    limits.max_image_width = Some(65_535);
    limits.max_image_height = Some(65_535);
    limits.max_alloc = Some(if big { BIG_PICTURE_ALLOC } else { 256 * 1024 * 1024 });
    reader.limits(limits);
    let format = reader.format();
    // AVIF, which the image crate can't read on its own.
    if format == Some(image::ImageFormat::Avif) || whisker_core::avif::is_avif(bytes) {
        let max_pixels = if big { BIG_PICTURE_ALLOC } else { 256 * 1024 * 1024 } / 4;
        let img = whisker_core::avif::decode(bytes, max_pixels).map_err(|e| format!("its AVIF data couldn't be read ({e:#})"))?;
        return Ok(finish(image::DynamicImage::ImageRgba8(img), max_w, max_h, square));
    }
    let img = match reader.decode() {
        Ok(img) => img,
        Err(e) => match svg(bytes, max_w, max_h) {
            Some(px) => image::DynamicImage::ImageRgba8(px),
            None => {
                return Err(match (format, &e) {
                    (_, image::ImageError::Limits(_)) => "it's too big to show".to_owned(),
                    (None, _) => "Whisker can't read this kind of image".to_owned(),
                    (Some(f), _) => format!("its {f:?} data couldn't be read ({e})"),
                });
            }
        },
    };
    Ok(finish(img, max_w, max_h, square))
}

/// A decoded picture shrunk to fit (or filled, cut round, for a square).
fn finish(img: image::DynamicImage, max_w: u32, max_h: u32, square: bool) -> Pixels {
    let img = if square {
        img.resize_to_fill(max_w, max_h, image::imageops::FilterType::Triangle)
    } else if img.width() > max_w || img.height() > max_h {
        img.resize(max_w, max_h, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut img = img.to_rgba8();
    if square {
        round(&mut img);
    }
    Pixels::clone_from_slice(img.as_raw(), img.width(), img.height())
}

/// Cuts a square picture (an avatar) to a circle with a smooth edge, so it
/// looks the same whatever draws it: the window's own round clipping isn't
/// smoothed everywhere (Windows), and the coloured circle under it showed
/// through at the edge as a thin ring.
fn round(img: &mut image::RgbaImage) {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let (cx, cy, r) = (w / 2.0, h / 2.0, w.min(h) / 2.0);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
        let cover = (r - d + 0.5).clamp(0.0, 1.0);
        if cover < 1.0 {
            p.0[3] = (p.0[3] as f32 * cover).round() as u8;
        }
    }
}

/// Whether a picture is at least `px` on its shorter side (a server's
/// "small copy" can be much smaller than asked for).
fn at_least(bytes: &[u8], px: u32) -> bool {
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .is_none_or(|(w, h)| w.min(h) >= px)
}

/// An SVG (or SVGZ) picture drawn to fit `max_w` × `max_h`. Nothing it
/// names is fetched: no web addresses and no files on this device (only
/// pictures inside the SVG itself are drawn), and text uses the fonts
/// already installed.
fn svg(bytes: &[u8], max_w: u32, max_h: u32) -> Option<image::RgbaImage> {
    use resvg::{tiny_skia, usvg};
    static FONTS: std::sync::OnceLock<std::sync::Arc<fontdb::Database>> = std::sync::OnceLock::new();
    let fonts = FONTS.get_or_init(|| {
        let mut db = fontdb::Database::new();
        #[cfg(target_os = "android")]
        db.load_fonts_dir("/system/fonts");
        #[cfg(not(target_os = "android"))]
        db.load_system_fonts();
        std::sync::Arc::new(db)
    });
    let mut opt = usvg::Options::default();
    opt.fontdb = fonts.clone();
    opt.image_href_resolver.resolve_string = Box::new(|_: &str, _: &usvg::Options| None);
    let tree = usvg::Tree::from_data(bytes, &opt).ok()?;
    let size = tree.size();
    let (w, h) = (size.width(), size.height());
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    // Vector: drawn at the size it's shown, up to 4× its own.
    let scale = (max_w as f32 / w).min(max_h as f32 / h).min(4.0);
    let (pw, ph) = (((w * scale).round() as u32).clamp(1, max_w.max(1)), ((h * scale).round() as u32).clamp(1, max_h.max(1)));
    let mut pixmap = tiny_skia::Pixmap::new(pw, ph)?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(pw as f32 / w, ph as f32 / h), &mut pixmap.as_mut());
    image::RgbaImage::from_raw(pw, ph, pixmap.take_demultiplied())
}

/// Opens a web link in the system browser. Only http(s) and mailto.
fn open_link(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:")) {
        return;
    }
    #[cfg(target_os = "linux")]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    // Phones: handed to the browser (this did nothing before: links could
    // only be copied).
    #[cfg(target_os = "android")]
    let r: std::io::Result<()> = if droid::open_url(url) { Ok(()) } else { Err(std::io::Error::other("no app on this phone opens links")) };
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos", target_os = "android")))]
    let r: std::io::Result<()> = Ok(());
    if let Err(e) = r {
        tracing::warn!("couldn't open link: {e}");
    }
}

/// Where played videos and audio go: the RAM folder, wiped on lock and quit.
fn media_dir(data_dir: &std::path::Path) -> PathBuf {
    whisker_core::stores::runtime_root(data_dir).join("media")
}

/// Plays a video (looping, sound off to start, like videos in chat apps)
/// or audio in mpv when it's installed, else in the system's player.
#[cfg(not(windows))]
fn play_file(path: &std::path::Path, video: bool) {
    let mut cmd = std::process::Command::new("mpv");
    cmd.arg("--force-window=yes").arg("--title=Whisker").arg("--no-terminal");
    // The file only: no playlists, no fetching addresses inside it.
    cmd.args(["--no-ytdl", "--load-unsafe-playlists=no", "--demuxer-lavf-o=protocol_whitelist=[file]"]);
    cmd.arg(format!("--demuxer-lavf-o-append=format_whitelist=[{}]", whisker_core::timeline::SAFE_FORMATS));
    if video {
        cmd.arg("--loop-file=inf").arg("--mute=yes");
    }
    match cmd.arg(path).spawn() {
        Ok(child) => EXTERNAL_PLAYERS.lock().unwrap().push(child),
        Err(_) => open_file(path),
    }
}

/// Players Whisker started (mpv): stopped when it locks.
static EXTERNAL_PLAYERS: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

/// Stops everything that plays or records: locking mustn't leave a hidden
/// vault's video playing out loud, or the microphone open.
fn stop_all_media(ui: &slint::Weak<AppWindow>) {
    #[cfg(any(target_os = "linux", target_os = "android", windows))]
    player::stop(ui);
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    let _ = ui;
    voice::cancel();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    call::drop_now();
    for mut c in EXTERNAL_PLAYERS.lock().unwrap().drain(..) {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// One way to get a message's preview: what to download (a thumbnail the
/// server makes, this many pixels across, or the file itself), and what it is.
type Attempt = (MediaSource, Option<u32>, Preview);

/// Times a preview is tried before it shows as failed.
const PREVIEW_TRIES: u8 = 6;
/// Longest a preview tried again waits for its server.
const PATIENT_PREVIEW: Duration = Duration::from_secs(180);
/// How long a failed preview waits before it's tried again when shown.
const RETRY_FAILED_PREVIEW: Duration = Duration::from_secs(60);

/// A download error, short enough to show under a picture: the server's
/// own words where it gave any.
fn short_reason(e: &str) -> String {
    let e = e.trim();
    let e = e.strip_prefix("the media request failed: ").unwrap_or(e);
    let mut out: String = e.chars().take(140).collect();
    if out.len() < e.len() {
        out.push('…');
    }
    out
}

/// Previews downloading at once, across the whole app. Each batch used to
/// get its own few, so a busy room sent dozens of requests at once and
/// servers turned some down (rate limits), leaving blank previews.
/// The biggest video or sound file downloaded whole to play it, when it
/// can't be played while it streams.
#[cfg(target_os = "android")]
const WHOLE_MAX: u64 = 200 * 1024 * 1024;
#[cfg(any(target_os = "linux", windows))]
const WHOLE_MAX: u64 = 600 * 1024 * 1024;

static PREVIEW_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);
/// The same for avatars.
static AVATAR_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);

/// Biggest picture downloaded whole when no thumbnail can be had.
/// Previews the room's file list fetches at once.
static FILE_LIST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
/// Size the server is asked to make the file list's previews at.
const FILE_THUMB_PX: u32 = 400;
/// Biggest encrypted picture with no preview of its own that the file list
/// fetches whole to show it (it's on a page with a few dozen others at most).
const MAX_LISTED_PICTURE_BYTES: u64 = 8 * 1024 * 1024;
/// Biggest plain picture the server is asked to make a preview of for the
/// file list (it reads all of it to do so).
const MAX_SERVER_THUMBNAILED: u64 = 200 * 1024 * 1024;
const MAX_FULL_PICTURE_BYTES: u64 = 25 * 1024 * 1024;

/// The ways to get `media`'s preview, best first: the sender's thumbnail,
/// one the server makes (it also turns pictures we can't read, like AVIF
/// or HEIC, into ones we can), then the file itself.
fn preview_attempts(media: &timeline::Media) -> Vec<Attempt> {
    let plain = matches!(media.source, MediaSource::Plain(_));
    let fits = |max: u64| media.size.is_none_or(|s| s <= max);
    let mut out = Vec::new();
    match media.kind {
        MediaKind::Image => {
            // Some apps send GIFs without saying so (no type, or a general
            // one): the name tells.
            let name = media.name.to_lowercase();
            let maybe_animated = matches!(media.mime.as_deref(), Some("image/gif" | "image/webp")) || name.ends_with(".gif") || name.ends_with(".webp");
            let animated = maybe_animated && fits(MAX_ANIMATION_BYTES);
            if animated {
                out.push((media.source.clone(), None, Preview::Animated));
            }
            if let Some(t) = &media.thumbnail {
                out.push((t.clone(), None, Preview::Still));
            }
            if plain {
                out.push((media.source.clone(), Some(640), Preview::Still));
            }
            if !animated && fits(MAX_FULL_PICTURE_BYTES) {
                out.push((media.source.clone(), None, Preview::Still));
            }
        }
        MediaKind::Video => {
            if let Some(t) = &media.thumbnail {
                out.push((t.clone(), None, Preview::Still));
            }
            // Sent without a poster (or it won't load): make one from the
            // video, reading only what's needed of it where it can.
            if plain {
                out.push((media.source.clone(), None, Preview::Remote));
            }
            if fits(MAX_POSTER_VIDEO_BYTES) {
                out.push((media.source.clone(), None, Preview::Video));
            }
        }
        MediaKind::Audio | MediaKind::File => {}
    }
    out
}

/// The first line of a room description that has something on it.
fn first_line(topic: &str) -> &str {
    topic
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

/// A file's `mxc://` address, for messages.
fn media_address(src: &MediaSource) -> &str {
    match src {
        MediaSource::Plain(u) => u.as_str(),
        MediaSource::Encrypted(f) => f.url.as_str(),
    }
}

/// Where a room preview was opened from, to go back there on Close.
#[derive(Debug, Clone)]
enum PreviewFrom {
    Explore,
    Room(Option<OwnedRoomId>),
}

/// The rows of a room that are drawn: `shown` of them (0: [`WINDOW`]),
/// ending with `end` (`None`: the newest, following new messages).
#[derive(Debug, Clone, Default)]
struct Win {
    end: Option<OwnedEventId>,
    shown: usize,
    /// Worked out when drawn: loaded rows above and below the drawn ones,
    /// and the drawn ones' ids.
    above: usize,
    below: usize,
    drawn: Vec<OwnedEventId>,
}

impl Win {
    fn shown(&self) -> usize {
        if self.shown == 0 { WINDOW } else { self.shown }
    }

    /// `rows` cut to the window (noting what's left out).
    fn cut<T>(&mut self, rows: &mut Vec<T>, id: impl Fn(&T) -> &OwnedEventId) {
        let all = rows.len();
        // The last drawn row deleted: the newest drawn one still there ends
        // the window instead (it went back to the newest messages, losing
        // your place).
        let at = |e: &OwnedEventId| rows.iter().position(|r| id(r) == e);
        let end = self.end.as_ref().and_then(|e| at(e).or_else(|| self.drawn.iter().rev().find_map(&at))).map_or(all, |i| i + 1);
        if end == all {
            self.end = None;
        }
        let start = end.saturating_sub(self.shown());
        rows.truncate(end);
        rows.drain(..start);
        (self.above, self.below) = (start, all - end);
        self.drawn = rows.iter().map(|r| id(r).clone()).collect();
    }
}

/// What a matrix.to link in a message points at.
#[derive(Debug, PartialEq)]
enum RoomLink {
    User(String),
    /// A room's id or address, and servers that know it.
    Room(String, Vec<String>),
}

fn room_link(url: &str) -> Option<RoomLink> {
    use matrix_sdk::ruma::MatrixToUri;
    use matrix_sdk::ruma::matrix_uri::MatrixId;
    let u = MatrixToUri::parse(url).ok()?;
    let via = u.via().iter().map(|v| v.to_string()).collect();
    match u.id() {
        MatrixId::User(user) => Some(RoomLink::User(user.to_string())),
        MatrixId::Room(id) => Some(RoomLink::Room(id.to_string(), via)),
        MatrixId::RoomAlias(alias) => Some(RoomLink::Room(alias.to_string(), via)),
        // A link to a message opens its room.
        MatrixId::Event(room, _) => Some(RoomLink::Room(room.to_string(), via)),
        _ => None,
    }
}

/// What a message preview is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Preview {
    Still,
    /// A GIF or WebP: every frame.
    Animated,
    /// A whole video, for a poster frame.
    Video,
    /// A poster frame read from a video on the server, through a relay
    /// (only the parts needed are fetched).
    Remote,
}

/// A poster frame (JPEG) for a downloaded video, via ffmpeg, which reads
/// the video (decrypted) from memory: it's never written out.
fn poster_of(video: &[u8]) -> Option<Vec<u8>> {
    whisker_core::timeline::poster_from_memory(video, None).map(|p| p.jpeg)
}

/// Opens a downloaded file in the app the system picks for it.
#[cfg(not(windows))]
fn open_file(path: &std::path::Path) {
    #[cfg(target_os = "linux")]
    let r = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(path).spawn();
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let r: std::io::Result<()> = Ok(());
    if let Err(e) = r {
        tracing::warn!("couldn't open the file: {e}");
    }
}

struct AccountRow {
    a: AccountSummary,
    unread: u64,
}
/// A room list row's place: what it is, and the part of the list (and
/// space) it's in. Rooms only move within that.
#[derive(Debug, Clone, PartialEq)]
struct RoomShape {
    id: String,
    header: bool,
    space: bool,
    section: spaces::Section,
    parent: Option<String>,
}

impl RoomShape {
    /// Its height in the list, as the room list draws it.
    fn height(&self) -> f32 {
        if self.header {
            28.0
        } else if self.space {
            44.0
        } else {
            58.0
        }
    }
}

/// Where row `from` goes when moved: `offset` pixels down (up if negative)
/// or, with `step`, to the next (previous) row of its own group. Returns the
/// room it goes next to, and whether after it; None if it stays.
fn move_target(rows: &[RoomShape], from: usize, offset: Option<f32>, step: i32) -> Option<(usize, bool)> {
    let me = rows.get(from)?;
    // The row that stands for `i` among `me`'s neighbours: itself, or the
    // space holding it at `me`'s level.
    let at_level = |mut i: usize| -> Option<usize> {
        loop {
            let r = &rows[i];
            if !r.header && r.section == me.section && r.parent == me.parent {
                return Some(i);
            }
            let p = r.parent.as_ref()?;
            i = rows.iter().position(|x| &x.id == p && !x.header)?;
        }
    };
    let target = match offset {
        Some(dy) => {
            let top: f32 = rows[..from].iter().map(RoomShape::height).sum();
            let aim = top + me.height() / 2.0 + dy;
            let mut y = 0.0;
            let mut hit = rows.len() - 1;
            for (i, r) in rows.iter().enumerate() {
                if aim < y + r.height() {
                    hit = i;
                    break;
                }
                y += r.height();
            }
            if aim < 0.0 {
                hit = 0;
            }
            // A heading: the first row of the part below it (or the last above).
            let hit = if rows[hit].header { if dy < 0.0 { (hit + 1).min(rows.len() - 1) } else { hit.saturating_sub(1) } } else { hit };
            at_level(hit)?
        }
        None => {
            let mut i = from as i64;
            loop {
                i += i64::from(step.signum());
                if i < 0 || i as usize >= rows.len() {
                    return None;
                }
                let r = &rows[i as usize];
                if !r.header && r.section == me.section && r.parent == me.parent {
                    break i as usize;
                }
            }
        }
    };
    (target != from).then_some((target, target > from))
}

struct RoomRowData {
    header: bool,
    section: spaces::Section,
    parent: Option<String>,
    depth: usize,
    space: bool,
    open: bool,
    pinned: bool,
    id: String,
    name: String,
    invite: bool,
    avatar: Option<OwnedMxcUri>,
    preview: String,
    time: String,
    unread: u64,
    /// Unread messages that don't notify (the room is muted, say): a grey count.
    quiet: u64,
    encrypted: bool,
}

impl Ctl {
    fn ui(&self, f: impl FnOnce(&AppWindow) + Send + 'static) {
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = ui.upgrade() {
                f(&u);
            }
        });
    }

    /// Reads something from the window. The window can only be read on
    /// Slint's thread: from the runtime's (where async work runs),
    /// `self.ui.upgrade()` is always None, so a search read its words as
    /// empty and found nothing. None once the window is gone.
    async fn read<T: Send + 'static>(&self, f: impl FnOnce(&AppWindow) -> T + Send + 'static) -> Option<T> {
        let ui = self.ui.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        slint::invoke_from_event_loop(move || {
            let _ = tx.send(ui.upgrade().map(|u| f(&u)));
        })
        .ok()?;
        rx.await.ok().flatten()
    }

    fn spawn(&self, f: impl Future<Output = ()> + Send + 'static) {
        self.rt.spawn(f);
    }

    /// Writes settings.json, off the window's thread and without holding
    /// the settings while the disk is written. Saves asked for while one is
    /// under way (a slider being dragged) become one more save after it.
    /// A failed save says so in the status line: the change holds until
    /// Whisker closes but won't be there next time.
    fn save_settings(&self) {
        use std::sync::atomic::Ordering;
        // How many saves were asked for since the last one began: the first
        // starts one, the rest are taken in by it.
        if self.saving.fetch_add(1, Ordering::AcqRel) != 0 {
            return;
        }
        let c = self.clone();
        self.rt.spawn_blocking(move || {
            loop {
                let asked = c.saving.load(Ordering::Acquire);
                let copy = c.settings.lock().unwrap().clone();
                if let Err(e) = copy.save(c.mgr.data_dir()) {
                    tracing::warn!("couldn't save settings: {e}");
                    c.status(format!("Couldn't save settings ({e}): changes last until Whisker closes"));
                }
                if c.saving.compare_exchange(asked, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    return;
                }
            }
        });
    }

    fn status(&self, msg: impl Into<String>) {
        // A send refused by the SDK for this session's trust says how to
        // fix it; network errors lose the request's whole address.
        let msg = tidy_error(&whisker_core::verify::explain_send_error(&msg.into()));
        self.ui(move |u| u.set_status(s(msg)));
    }

    fn settings_msg(&self, msg: impl Into<String>) {
        let msg = msg.into();
        self.ui(move |u| u.set_settings_message(s(msg)));
    }

    fn touch(&self) {
        self.st.lock().unwrap().last_activity = Some(Instant::now());
    }

    fn current(&self) -> Option<RoomKey> {
        let st = self.st.lock().unwrap();
        Some((st.account?, st.room.clone()?))
    }

    async fn current_room(&self) -> Option<(RoomKey, matrix_sdk::Room)> {
        let key = self.current()?;
        let room = self.mgr.client(key.0).await?.get_room(&key.1)?;
        Some((key, room))
    }

    // ---- images ----

    /// Fetches avatars not cached yet, then redraws what shows them.
    fn fetch_avatars(&self, account: AccountId, mxcs: impl IntoIterator<Item = OwnedMxcUri>) {
        let wanted: Vec<OwnedMxcUri> = {
            let cache = self.avatars.lock().unwrap();
            let mut loading = self.loading.lock().unwrap();
            mxcs.into_iter().filter(|m| !cache.contains_key(m) && loading.insert(m.to_string())).collect()
        };
        if wanted.is_empty() {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(account).await else {
                return;
            };
            // Several at once: one slow server shouldn't hold up the rest.
            let mut jobs = tokio::task::JoinSet::new();
            for m in wanted {
                let (c, client) = (c.clone(), client.clone());
                jobs.spawn(async move {
                    let _slot = AVATAR_SLOTS.acquire().await;
                    // The server's small copy first; when it gives one we can't
                    // read (or none), the picture itself.
                    let thumb = timeline::thumbnail(&client, &m, AVATAR_PX).await;
                    let thumb_failed = thumb.is_err();
                    let mut px = match thumb {
                        Ok(b) => tokio::task::spawn_blocking(move || decode(&b, AVATAR_PX, AVATAR_PX, true)).await.ok().flatten(),
                        Err(_) => None,
                    };
                    let mut unreachable = thumb_failed;
                    if px.is_none() {
                        match timeline::download(&client, &MediaSource::Plain(m.clone()), None).await {
                            Ok(b) => px = tokio::task::spawn_blocking(move || decode(&b, AVATAR_PX, AVATAR_PX, true)).await.ok().flatten(),
                            Err(_) => unreachable = true,
                        }
                    }
                    drop(_slot);
                    match px {
                        Some(p) => {
                            c.avatars.lock().unwrap().insert(m.clone(), Some(p));
                            c.avatar_tries.lock().unwrap().remove(&m);
                            c.loading.lock().unwrap().remove(m.as_str());
                        }
                        // A download failed (busy server, rate limit, offline):
                        // try again by itself, sooner at first. Only a picture
                        // that came but can't be read is given up on.
                        None if unreachable => {
                            let tries = {
                                let mut t = c.avatar_tries.lock().unwrap();
                                let n = t.entry(m.clone()).or_insert(0);
                                *n = n.saturating_add(1);
                                *n
                            };
                            let wait = Duration::from_secs(match tries {
                                1 => 30,
                                2 => 60,
                                3 => 120,
                                _ => 300,
                            });
                            let c2 = c.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(wait).await;
                                c2.loading.lock().unwrap().remove(m.as_str());
                                c2.fetch_avatars(account, [m]);
                            });
                        }
                        None => {
                            c.avatars.lock().unwrap().insert(m.clone(), None);
                            c.loading.lock().unwrap().remove(m.as_str());
                        }
                    }
                });
            }
            while jobs.join_next().await.is_some() {}
            c.refresh_accounts_only().await;
            c.refresh_rooms().await;
            c.show_messages().await;
            c.show_explore().await;
        });
    }

    /// Fetches image previews for messages in the open room.
    /// Loads previews: image thumbnails, video poster frames, and whole
    /// animated GIF/WebP files (so they play). A few at a time, decoded off
    /// the network threads.
    fn fetch_pictures(&self, key: &RoomKey, items: &[HistoryItem]) {
        self.typeset_blocks(key, items);
        self.fetch_link_cards(key, items);
        let items = &self.resolve_links(key, items);
        let wanted: Vec<(OwnedEventId, Vec<Attempt>)> = {
            let mut guard = self.st.lock().unwrap();
            let st = &mut *guard;
            // Failed a while ago (not unreadable, just not fetched): tried
            // again whenever it's shown, at most once a minute. A failure
            // used to stay until clicked, so pictures from while a server
            // was down never came back.
            let again: Vec<OwnedEventId> = items
                .iter()
                .filter(|m| matches!(st.pictures.get(&m.event_id), Some(None)) && !st.picture_unreadable.contains(&m.event_id))
                .filter(|m| st.picture_failed_at.get(&m.event_id).is_none_or(|t| t.elapsed() >= RETRY_FAILED_PREVIEW))
                .map(|m| m.event_id.clone())
                .collect();
            for id in again {
                st.pictures.remove(&id);
                st.picture_tries.remove(&id);
                st.picture_failed_at.remove(&id);
            }
            let mut loading = self.loading.lock().unwrap();
            // Newest first: those are the ones in view when a room opens.
            items
                .iter()
                .rev()
                .filter_map(|m| {
                    let media = m.media.as_ref().filter(|x| !filters::hides(&m.sender, x))?;
                    if st.pictures.contains_key(&m.event_id) {
                        return None;
                    }
                    let attempts = preview_attempts(media);
                    (!attempts.is_empty() && loading.insert(m.event_id.to_string())).then(|| (m.event_id.clone(), attempts))
                })
                .collect()
        };
        if wanted.is_empty() {
            return;
        }
        let (c, account, room) = (self.clone(), key.0, key.1.clone());
        self.spawn(async move {
            let Some(client) = c.mgr.client(account).await else {
                // Not online yet: asked for again when next shown, instead
                // of staying "loading" for good.
                let mut loading = c.loading.lock().unwrap();
                for (id, _) in &wanted {
                    loading.remove(id.as_str());
                }
                return;
            };
            for (id, attempts) in wanted {
                let (c, client, room) = (c.clone(), client.clone(), room.clone());
                tokio::spawn(async move {
                    let _slot = PREVIEW_SLOTS.acquire().await;
                    // The room was left while this waited its turn (far back
                    // in a busy room, thousands wait): it isn't fetched for
                    // nobody, holding up the room now open. It's asked for
                    // again when its message is back on screen.
                    if c.current() != Some((account, room.clone())) {
                        c.loading.lock().unwrap().remove(id.as_str());
                        return;
                    }
                    // Each way in turn: another server may not make thumbnails,
                    // or send one we can't read.
                    let (mut decoded, mut failed) = ((None, None), false);
                    // The whole GIF couldn't be fetched (a busy server), so a
                    // still preview stands in: it's fetched again later.
                    let mut animation_missed = None;
                    // What went wrong last, shown under the picture if it
                    // never loads.
                    let mut why = None;
                    // Why what came couldn't be read as a picture.
                    let mut unreadable_why: Option<String> = None;
                    // Tried before and the server didn't answer: this time it
                    // gets as long as a file being saved does (up to a few
                    // minutes), as a slow server, or one still fetching the
                    // file from another server, starts answering late. A
                    // forward, which waits like that, got the very file a
                    // preview had given up on.
                    let patient = c.st.lock().unwrap().picture_tries.get(&id).is_some_and(|n| *n > 0);
                    for (src, thumb, what) in attempts {
                        if let (Preview::Remote, MediaSource::Plain(mxc)) = (what, &src) {
                            let poster = files::look_at_video(&client, mxc, true).await.and_then(|(_, p)| p);
                            match poster {
                                Some(p) => {
                                    decoded = (tokio::task::spawn_blocking(move || decode(&p.jpeg, 720, 600, false)).await.ok().flatten(), None);
                                    if decoded.0.is_some() {
                                        break;
                                    }
                                }
                                None => tracing::debug!("couldn't read a frame of {mxc} through the relay"),
                            }
                            continue;
                        }
                        let fetch = timeline::download_in(&client, &room, &src, thumb);
                        let got = if patient {
                            match tokio::time::timeout(PATIENT_PREVIEW, whisker_core::media_fetch::with_progress(Default::default(), fetch)).await {
                                Ok(r) => r,
                                Err(_) => Err(anyhow::anyhow!("the server took too long to answer")),
                            }
                        } else {
                            fetch.await
                        };
                        match got {
                            Ok(b) => {
                                // What came, if it isn't a picture: says what the server sent.
                                let head: Vec<u8> = b.iter().take(64).copied().collect();
                                let len = b.len();
                                let (got, err) = tokio::task::spawn_blocking(move || {
                                    let still = |b: &[u8]| decode_within(b, 720, 600, false, false);
                                    match what {
                                        Preview::Video => ((poster_of(&b).and_then(|jpeg| still(&jpeg).ok()), None), None),
                                        Preview::Animated => {
                                            let frames = ui::decode_frames(&b, 720, 600);
                                            // A still that won't read where the frames
                                            // did (a slightly broken file): the first
                                            // frame stands in, rather than "couldn't
                                            // load" over a playing picture.
                                            match (still(&b), &frames) {
                                                (Ok(px), _) => ((Some(px), frames), None),
                                                (Err(_), Some((f, _))) => ((f.first().cloned(), frames), None),
                                                (Err(e), None) => ((None, None), Some(e)),
                                            }
                                        }
                                        Preview::Still | Preview::Remote => match still(&b) {
                                            Ok(px) => ((Some(px), None), None),
                                            Err(e) => ((None, None), Some(e)),
                                        },
                                    }
                                })
                                .await
                                .unwrap_or(((None, None), None));
                                decoded = got;
                                if decoded.0.is_some() {
                                    break;
                                }
                                if let Some(e) = err {
                                    unreadable_why = Some(e);
                                }
                                tracing::warn!(
                                    "a preview of {id} ({}, thumbnail {thumb:?}, scaled) isn't a picture Whisker can read: {len} bytes, starting {}",
                                    media_address(&src),
                                    whisker_core::hex(&head)
                                );
                            }
                            // Too big for the server to preview: no
                            // preview, not a failure to try again.
                            Err(e) if whisker_core::media_fetch::is_too_large(&format!("{e:#}")) => {
                                tracing::debug!("no preview of {id}: the server says it's too large");
                            }
                            Err(e) => {
                                failed = true;
                                why = Some(format!("{e:#}"));
                                tracing::warn!(
                                    "couldn't fetch a preview of {id} ({}): {e:#}",
                                    media_address(&src)
                                );
                                if what == Preview::Animated {
                                    animation_missed = Some(src.clone());
                                }
                            }
                        }
                    }
                    // A download failed: try again a little later, as a click
                    // on "try again" would. Busy servers, rate limits and
                    // files still on their way from another server all
                    // clear up on their own; answers like "not found" can
                    // too, while the account's server is still fetching it.
                    if decoded.0.is_none() && failed {
                        let tries = {
                            let mut st = c.st.lock().unwrap();
                            let n = st.picture_tries.entry(id.clone()).or_default();
                            *n += 1;
                            *n
                        };
                        if tries < PREVIEW_TRIES {
                            drop(_slot);
                            tokio::time::sleep(Duration::from_secs(
                                (30 * 2u64.pow(u32::from(tries) - 1)).min(300),
                            ))
                            .await;
                            c.loading.lock().unwrap().remove(id.as_str());
                            let key = (account, room);
                            let item = c.st.lock().unwrap().messages.get(&key).and_then(|l| l.iter().find(|m| m.event_id == id).cloned());
                            if let Some(item) = item {
                                c.fetch_pictures(&key, &[item]);
                            }
                            return;
                        }
                    }
                    {
                        let mut st = c.st.lock().unwrap();
                        if decoded.0.is_none() && !failed {
                            st.picture_unreadable.insert(id.clone());
                            // Says which kind of picture it was and what went
                            // wrong, so a file that doesn't show can be told apart.
                            let note = match &unreadable_why {
                                Some(w) => format!("Whisker can't read this picture: {w}"),
                                None => "Whisker can't read this kind of picture".into(),
                            };
                            st.picture_errors.insert(id.clone(), note);
                        } else if decoded.0.is_none() {
                            st.picture_errors.insert(id.clone(), why.map(|w| short_reason(&w)).unwrap_or_default());
                            st.picture_failed_at.insert(id.clone(), Instant::now());
                        } else {
                            st.picture_errors.remove(&id);
                        }
                        st.pictures.insert(id.clone(), decoded.0);
                        if let Some(f) = decoded.1 {
                            st.animations.insert(id.clone(), f);
                        }
                    }
                    c.loading.lock().unwrap().remove(id.as_str());
                    c.update_message(&(account, room.clone()), &id);
                    if let Some(src) = animation_missed.filter(|_| c.st.lock().unwrap().pictures.get(&id).is_some_and(Option::is_some)) {
                        c.fetch_animation_later((account, room), id, src);
                    }
                });
            }
        });
    }

    /// Messages with ```typst code blocks, when Typst is on: typeset, shown
    /// as a card under the text (instead of a link preview). One at a time,
    /// in the order they're shown.
    fn typeset_blocks(&self, key: &RoomKey, items: &[HistoryItem]) {
        if !self.settings.lock().unwrap().typst {
            return;
        }
        let mut todo = Vec::new();
        {
            let mut st = self.st.lock().unwrap();
            for m in items {
                if m.media.is_some() || st.link_cards.contains_key(&m.event_id) || timeline::is_undecryptable(&m.body) {
                    continue;
                }
                let Some(src) = typeset::blocks(&m.body) else { continue };
                st.link_cards.insert(m.event_id.clone(), ui::LinkCard { site: TYPST_CARD.into(), state: ui::CardState::Loading, ..Default::default() });
                todo.push((m.event_id.clone(), src));
            }
        }
        if todo.is_empty() {
            return;
        }
        let (c, key) = (self.clone(), key.clone());
        self.spawn(async move {
            static QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            for (id, src) in todo {
                let got = {
                    let _turn = QUEUE.lock().await;
                    typeset::render_async(src).await
                };
                let card = match got {
                    Ok(img) => {
                        // Card-sized (it's at most 400 px wide there).
                        let px = tokio::task::spawn_blocking(move || {
                            let img = if img.width() > 1000 { image::imageops::resize(&img, 1000, (img.height() as u64 * 1000 / img.width() as u64).max(1) as u32, image::imageops::FilterType::Triangle) } else { img };
                            Pixels::clone_from_slice(img.as_raw(), img.width(), img.height())
                        })
                        .await
                        .ok();
                        ui::LinkCard { site: TYPST_CARD.into(), picture: px, state: ui::CardState::Ready, ..Default::default() }
                    }
                    Err(e) => ui::LinkCard { site: TYPST_CARD.into(), description: e, state: ui::CardState::Ready, ..Default::default() },
                };
                // Turned off meanwhile: not shown.
                if !c.settings.lock().unwrap().typst {
                    return;
                }
                c.st.lock().unwrap().link_cards.insert(id.clone(), card);
                c.update_message(&key, &id);
            }
        });
    }

    /// Link previews for messages with a web link: offered (a tap loads
    /// it) or loaded straight away, as Settings say.
    fn fetch_link_cards(&self, key: &RoomKey, items: &[HistoryItem]) {
        let mode = self.settings.lock().unwrap().link_previews;
        if mode == 0 {
            return;
        }
        let mut load = Vec::new();
        {
            let mut st = self.st.lock().unwrap();
            for m in items {
                if m.media.is_some() || m.notice || st.link_cards.contains_key(&m.event_id) || timeline::is_undecryptable(&m.body) {
                    continue;
                }
                let Some(url) = format::links(&m.body).into_iter().find(|l| ui::LinkCard::wanted(l)) else { continue };
                let state = if mode == 2 { ui::CardState::Loading } else { ui::CardState::Offer };
                st.link_cards.insert(m.event_id.clone(), ui::LinkCard { url: url.clone(), state, ..Default::default() });
                if mode == 2 {
                    load.push((m.event_id.clone(), url));
                }
            }
        }
        for (id, url) in load {
            self.load_link_card(key, id, url);
        }
    }

    /// Fetches one link preview (through the account's proxy).
    fn load_link_card(&self, key: &RoomKey, id: OwnedEventId, url: String) {
        let (c, key) = (self.clone(), key.clone());
        self.spawn(async move {
            let proxy = c.mgr.fetch_proxy(key.0, &url).await;
            let invidious = c.invidious();
            let got = {
                let _slot = PREVIEW_SLOTS.acquire().await;
                whisker_core::link_preview::fetch(&url, proxy.as_deref(), invidious.as_ref()).await
            };
            let card = match got {
                Ok(p) => {
                    let picture = match p.image {
                        Some(b) => tokio::task::spawn_blocking(move || decode(&b, 720, 400, false)).await.ok().flatten(),
                        None => None,
                    };
                    ui::LinkCard { url: p.url, site: p.site, title: p.title, description: p.description, picture, video: p.video, state: ui::CardState::Ready }
                }
                Err(e) => {
                    tracing::debug!("no preview for a link: {e:#}");
                    ui::LinkCard { url, state: ui::CardState::Failed, ..Default::default() }
                }
            };
            c.st.lock().unwrap().link_cards.insert(id.clone(), card);
            c.update_message(&key, &id);
        });
    }

    /// Fetches a GIF or WebP whose still preview stands in for it, a few
    /// times with longer waits, and plays it once it's in.
    fn fetch_animation_later(&self, key: RoomKey, id: OwnedEventId, src: MediaSource) {
        let c = self.clone();
        self.spawn(async move {
            for tries in 0..PREVIEW_TRIES {
                tokio::time::sleep(Duration::from_secs((30 * 2u64.pow(u32::from(tries))).min(300))).await;
                let Some(client) = c.mgr.client(key.0).await else { return };
                let got = {
                    let _slot = PREVIEW_SLOTS.acquire().await;
                    timeline::download_in(&client, &key.1, &src, None).await
                };
                let Ok(b) = got else { continue };
                if let Ok(Some(f)) = tokio::task::spawn_blocking(move || ui::decode_frames(&b, 720, 600)).await {
                    c.st.lock().unwrap().animations.insert(id.clone(), f);
                    c.update_message(&key, &id);
                }
                return;
            }
        });
    }

    /// Forgets a preview that couldn't be loaded and tries again.
    fn retry_picture(&self, key: &RoomKey, m: HistoryItem) {
        {
            let mut st = self.st.lock().unwrap();
            st.pictures.remove(&m.event_id);
            st.picture_tries.remove(&m.event_id);
            st.picture_errors.remove(&m.event_id);
        }
        self.update_message(key, &m.event_id);
        self.fetch_pictures(key, &[m]);
    }

    /// Messages that are only a file's link show that file: asks its
    /// server what it is (once per file), fills that in, and returns
    /// `items` with what's already known filled in.
    fn resolve_links(&self, key: &RoomKey, items: &[HistoryItem]) -> Vec<HistoryItem> {
        let mut out = items.to_vec();
        let (mut ask, mut filled) = (Vec::new(), Vec::new());
        {
            let mut guard = self.st.lock().unwrap();
            let st = &mut *guard;
            for m in &mut out {
                let Some(media) = m.media.as_mut().filter(|x| x.linked) else { continue };
                // Not even asked about when its sender's files are hidden.
                if filters::hides(&m.sender, media) {
                    continue;
                }
                let MediaSource::Plain(mxc) = &media.source else { continue };
                match st.linked.get(mxc) {
                    Some(Some(file)) if media.mime.is_none() => {
                        files::fill(media, file);
                        if let Some(x) = st.messages.get_mut(key).and_then(|l| l.iter_mut().find(|x| x.event_id == m.event_id)) {
                            x.media.clone_from(&m.media);
                        }
                        filled.push(m.event_id.clone());
                    }
                    Some(_) => {}
                    None => {
                        if self.loading.lock().unwrap().insert(mxc.to_string()) {
                            ask.push(mxc.clone());
                        }
                    }
                }
            }
        }
        // Known from before: redraw them as the file they link to.
        for id in &filled {
            self.update_message(key, id);
        }
        if ask.is_empty() {
            return out;
        }
        let (c, key) = (self.clone(), key.clone());
        self.spawn(async move {
            let Some(client) = c.mgr.client(key.0).await else { return };
            for mxc in ask {
                let file = files::probe(&client, &mxc).await.inspect_err(|e| tracing::warn!("couldn't look up {mxc}: {e:#}")).ok();
                c.loading.lock().unwrap().remove(mxc.as_str());
                let filled: Vec<HistoryItem> = {
                    let mut st = c.st.lock().unwrap();
                    st.linked.insert(mxc.clone(), file.clone());
                    let Some(file) = file else { continue };
                    let Some(list) = st.messages.get_mut(&key) else { continue };
                    list.iter_mut()
                        .filter(|m| m.media.as_ref().is_some_and(|x| x.linked && matches!(&x.source, MediaSource::Plain(u) if *u == mxc)))
                        .map(|m| {
                            if let Some(x) = m.media.as_mut() {
                                files::fill(x, &file);
                            }
                            m.clone()
                        })
                        .collect()
                };
                for m in &filled {
                    c.update_message(&key, &m.event_id);
                }
                c.fetch_pictures(&key, &filled);
            }
        });
        out
    }

    // ---- vaults ----

    async fn unlock(&self, pass: String) {
        self.ui(|u| {
            u.set_busy(true);
            u.set_error(s(""));
        });
        let pass = match self.with_keyfiles("unlock", &pass) {
            Ok(p) => p,
            Err(e) => {
                return self.ui(move |u| {
                    u.set_busy(false);
                    u.set_error(s(e));
                });
            }
        };
        let res = if self.mgr.is_empty() { self.mgr.create_vault(&pass).await.map(|v| vec![v]) } else { self.mgr.unlock(&pass).await };
        match res {
            Ok(v) if v.is_empty() => self.ui(|u| {
                u.set_busy(false);
                u.set_error(s("No vault opens with that passphrase."));
            }),
            Ok(vaults) => {
                self.ui(|u| {
                    u.set_busy(false);
                    u.set_first_run(false);
                    u.set_screen(1);
                });
                self.after_unlock(vaults).await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| {
                    u.set_busy(false);
                    u.set_error(s(m));
                });
            }
        }
    }

    async fn after_unlock(&self, vaults: Vec<VaultId>) {
        // Looking for a newer Whisker, once a day while it runs (when
        // that's on). Started once the first vault is open: it goes through
        // an account's proxy when one has one, which only shows then.
        {
            static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let c = self.clone();
                self.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    loop {
                        if c.settings.lock().unwrap().auto_update {
                            c.look_for_update(false).await;
                        }
                        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
                    }
                });
            }
        }
        {
            let mut st = self.st.lock().unwrap();
            if st.main_vault.is_none() {
                st.main_vault = vaults.first().cloned();
            }
        }
        let mut handles = Vec::new();
        for v in &vaults {
            if let Some(words) = self.mgr.extra::<Vec<String>>(v, spell::VAULT_KEY).await {
                spell::add_custom(words);
            }
            let own: String = self.mgr.extra(v, writing::WORDS_KEY).await.unwrap_or_default();
            self.st.lock().unwrap().own_words.insert(v.clone(), own);
            let mut rules: Vec<filters::MediaRule> = self.mgr.extra(v, filters::VAULT_KEY).await.unwrap_or_default();
            // Rules older versions kept in settings.json go into the first
            // vault opened, and out of that file.
            let legacy = std::mem::take(&mut self.settings.lock().unwrap().media_rules);
            if !legacy.is_empty() {
                rules = filters::merged([&rules, &legacy]);
                match self.mgr.set_extra(v, filters::VAULT_KEY, &rules).await {
                    Ok(()) => {
                        self.save_settings();
                    }
                    Err(e) => {
                        tracing::warn!("couldn't move the Filters rules into the vault: {e:#}");
                        self.settings.lock().unwrap().media_rules = legacy;
                    }
                }
            }
            self.st.lock().unwrap().vault_rules.insert(v.clone(), rules);
            let kept = self.mgr.extra::<Vec<Sticker>>(v, stickers::VAULT_KEY).await.unwrap_or_default();
            let emoji = self.mgr.extra::<Vec<Sticker>>(v, stickers::EMOJI_KEY).await.unwrap_or_default();
            self.st.lock().unwrap().vault_stickers.insert(v.clone(), (kept, emoji));
            handles.extend(whisker_agent::start_vault(&self.mgr, v).await);
        }
        self.note_account_vaults().await;
        self.sticker_vault_changed(true);
        self.vault_rules_changed();
        {
            let mut st = self.st.lock().unwrap();
            for (account, h) in handles {
                if let Some(old) = st.agents.insert(account, h) {
                    old.abort();
                }
            }
            st.last_activity = Some(Instant::now());
            if let Some(v) = vaults.last() {
                st.active_vault = Some(v.clone());
            }
        }
        self.refresh_accounts().await;
        self.show_hidden_count().await;
        let waiting = !self.st.lock().unwrap().sharing.is_empty();
        if waiting {
            self.open_share().await;
        }
    }

    /// The open vaults, the one unlocked at the start first, with their
    /// names as shown ("Main vault", "Hidden vault 1"…).
    async fn vault_list(&self) -> Vec<(VaultId, String)> {
        let mut open = self.mgr.open_vaults().await;
        open.sort();
        let main = self.st.lock().unwrap().main_vault.clone();
        if let Some(m) = &main
            && let Some(i) = open.iter().position(|v| v == m)
        {
            let m = open.remove(i);
            open.insert(0, m);
        }
        let mut n = 0;
        let list: Vec<(VaultId, String)> = open
            .into_iter()
            .map(|v| {
                if Some(&v) == main.as_ref() {
                    (v, "Main vault".to_owned())
                } else {
                    n += 1;
                    (v, format!("Hidden vault {n}"))
                }
            })
            .collect();
        self.st.lock().unwrap().vault_names = list.clone();
        list
    }

    /// The `i`th vault as last shown by [`Self::vault_list`].
    fn vault_list_now(&self, i: usize) -> Option<(VaultId, String)> {
        self.st.lock().unwrap().vault_names.get(i).cloned()
    }

    /// Draws the settings page that's open again (an account's page then
    /// offers the vaults open now).
    async fn reopen_settings(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let _ = tx.send(ui.upgrade().map(|u| u.get_nav_selected().to_string()));
        });
        if let Ok(Some(id)) = rx.await {
            self.open_settings(id).await;
        }
    }

    /// Says in settings how many hidden vaults are open.
    async fn show_hidden_count(&self) {
        let n = self.vault_list().await.iter().filter(|(_, n)| n != "Main vault").count() as i32;
        self.ui(move |u| u.global::<Prefs>().set_hidden_vaults(n));
    }

    /// Locks every vault but the one unlocked at the start: their accounts
    /// stop and vanish, the others keep running.
    async fn lock_hidden(&self) {
        let list = self.vault_list().await;
        let hidden: Vec<VaultId> = list.into_iter().filter(|(_, n)| n != "Main vault").map(|(v, _)| v).collect();
        if hidden.is_empty() {
            return;
        }
        if let Err(e) = self.close_vaults(&hidden, false).await {
            return self.settings_msg(format!("{e:#}"));
        }
        self.settings_msg("Hidden vaults locked. Their accounts are gone until you unlock them again.");
    }

    /// Destroys every vault that isn't open, decoys included: for a hidden
    /// vault whose passphrase is forgotten (see `vault::wipe_except`).
    async fn wipe_unopened(&self) {
        self.settings_msg("Destroying every vault that isn't open…");
        self.settings_msg(match self.mgr.wipe_unopened().await {
            Ok(()) => "Done. Every vault that wasn't open is now random bytes, like the decoys, and nothing opens it again. The vaults that were open are untouched.".to_owned(),
            Err(e) => format!("Couldn't destroy them: {e:#}"),
        });
    }

    /// Deletes the hidden vault `pass` opens (unlocking it first, so its
    /// accounts can be signed out), never the main one.
    async fn delete_hidden(&self, pass: String) {
        let pass = match self.with_keyfiles("hidden", &pass) {
            Ok(p) => p,
            Err(e) => return self.settings_msg(e),
        };
        self.settings_msg("Looking for the vault…");
        let id = match self.mgr.vault_for_passphrase(&pass).await {
            Ok(Some(id)) => id,
            Ok(None) => return self.settings_msg("No vault opens with that passphrase. Nothing was deleted."),
            Err(e) => return self.settings_msg(format!("{e:#}")),
        };
        if self.st.lock().unwrap().main_vault.as_ref() == Some(&id) {
            return self.settings_msg("That's your main vault, which can't be deleted here. Nothing was deleted.");
        }
        if !self.mgr.open_vaults().await.contains(&id) {
            match self.mgr.unlock(&pass).await {
                Ok(v) if v.contains(&id) => {}
                Ok(_) => return self.settings_msg("That vault couldn't be opened. Nothing was deleted."),
                Err(e) => return self.settings_msg(format!("{e:#}")),
            }
        }
        match self.close_vaults(std::slice::from_ref(&id), true).await {
            Ok(()) => self.settings_msg("Hidden vault deleted. Its accounts are signed out here and on their servers, and its file is now random bytes like the decoys, so nothing opens it again."),
            Err(e) => self.settings_msg(format!("Couldn't delete the vault: {e:#}")),
        }
    }

    /// Locks (or with `delete`, deletes) `hidden`: their accounts stop and
    /// vanish, the others keep running.
    async fn close_vaults(&self, hidden: &[VaultId], delete: bool) -> anyhow::Result<()> {
        let hidden = hidden.to_vec();
        let gone: HashSet<AccountId> = self.mgr.accounts().await.into_iter().filter(|a| hidden.contains(&a.vault)).map(|a| a.id).collect();
        // Their AI agents stop first.
        {
            let mut st = self.st.lock().unwrap();
            for id in &gone {
                if let Some(h) = st.agents.remove(id) {
                    h.abort();
                }
            }
        }
        if self.current().is_some_and(|k| gone.contains(&k.0)) {
            let ui = self.ui.clone();
            let _ = tokio::task::spawn_blocking(move || stop_all_media(&ui)).await;
        }
        let mut failed = None;
        for v in &hidden {
            if delete {
                if let Err(e) = self.mgr.delete_vault(v).await {
                    failed = Some(e);
                }
            } else {
                self.mgr.lock_vault(v).await;
            }
        }
        // Nothing of theirs stays in memory or on screen.
        {
            let mut st = self.st.lock().unwrap();
            let theirs = |k: &RoomKey| gone.contains(&k.0);
            st.messages.retain(|k, _| !theirs(k));
            st.older.retain(|k, _| !theirs(k));
            st.older_failed.retain(|k, _| !theirs(k));
            st.reactions.retain(|k, _| !theirs(k));
            st.votes.retain(|k, _| !theirs(k));
            st.space_rooms.retain(|k, _| !theirs(k));
            st.redecrypting.retain(|k| !theirs(k));
            st.notified.retain(|k, _| !theirs(k));
            st.typing.retain(|k, _| !theirs(k));
            st.members_cache.retain(|k, _| !theirs(k));
            st.marks.retain(|k, _| !theirs(k));
            st.marks_pending.retain(|k| !theirs(k));
            st.cleared.retain(|k, _| !theirs(k));
            st.fresh.retain(|k, _| !theirs(k));
            st.trust.retain(|k, _| !gone.contains(&k.0));
            st.synced.retain(|a| !gone.contains(a));
            st.offline.retain(|a| !gone.contains(a));
            st.detected.retain(|a, _| !gone.contains(a));
            st.pending_cards.retain(|a, _| !gone.contains(a));
            st.twin_queue.retain(|(a, b), _| !gone.contains(a) && !gone.contains(b));
            if st.files.as_ref().is_some_and(|f| theirs(&f.key)) {
                st.files = None;
            }
            if st.account.is_some_and(|a| gone.contains(&a)) {
                st.account = None;
                st.room = None;
                st.thread = None;
                st.reply_to = None;
                st.editing = None;
            }
            if st.active_vault.as_ref().is_some_and(|v| hidden.contains(v)) {
                st.active_vault = st.main_vault.clone();
            }
            st.vault_stickers.retain(|v, _| !hidden.contains(v));
            st.vault_rules.retain(|v, _| !hidden.contains(v));
        }
        self.note_account_vaults().await;
        self.sticker_vault_changed(true);
        self.vault_rules_changed();
        self.refresh_accounts().await;
        self.refresh_rooms().await;
        self.show_messages().await;
        self.show_hidden_count().await;
        self.open_settings("general".to_owned()).await;
        failed.map_or(Ok(()), Err)
    }

    async fn unlock_more(&self, pass: String) {
        let pass = match self.with_keyfiles("hidden", &pass) {
            Ok(p) => p,
            Err(e) => return self.settings_msg(e),
        };
        match self.mgr.unlock(&pass).await {
            // Already open (just made, say): that's not "no vault".
            Ok(v) if v.is_empty() && self.mgr.passphrase_in_use(&pass, None).await.unwrap_or(false) => {
                self.settings_msg("That vault is already unlocked. To put an account in it, open the account on the left and pick the vault under Vault.");
            }
            Ok(v) if v.is_empty() => self.settings_msg("No locked vault opens with that passphrase."),
            Ok(v) => {
                self.after_unlock(v).await;
                self.show_hidden_count().await;
                self.reopen_settings().await;
                self.settings_msg("Hidden vault unlocked. New accounts go into it until you lock it, and accounts you have can be moved into it (open one below, then Vault).");
            }
            Err(e) => self.settings_msg(format!("{e:#}")),
        }
    }

    async fn create_hidden(&self, pass: String) {
        let keyed = self.st.lock().unwrap().keyfiles.get("hidden").is_some_and(|k| !k.is_empty());
        if pass.chars().count() < 8 && !keyed {
            return self.settings_msg("Use at least 8 characters (or keyfiles).");
        }
        let pass = match self.with_keyfiles("hidden", &pass) {
            Ok(p) => p,
            Err(e) => return self.settings_msg(e),
        };
        // One passphrase opening two vaults (the main one included, which
        // is open now) would open both: handing it over would give the
        // hidden one away.
        self.settings_msg("Checking the passphrase isn't used already…");
        match self.mgr.passphrase_in_use(&pass, None).await {
            Ok(false) => {}
            Ok(true) => return self.settings_msg("That passphrase already opens one of your vaults. A hidden vault needs a passphrase of its own."),
            Err(e) => return self.settings_msg(format!("{e:#}")),
        }
        match self.mgr.create_vault(&pass).await {
            Ok(v) => {
                self.st.lock().unwrap().active_vault = Some(v);
                self.show_hidden_count().await;
                self.reopen_settings().await;
                self.settings_msg("Hidden vault created. Accounts you add now go into it, and accounts you have can be moved into it (open one below, then Vault).");
            }
            Err(e) => self.settings_msg(format!("{e:#}")),
        }
    }

    async fn lock(&self) {
        // A call going on is hung up first, while the account can still say so.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.call_hangup().await;
        self.locks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // First: sound and the microphone stop at once.
        let ui = self.ui.clone();
        let _ = tokio::task::spawn_blocking(move || stop_all_media(&ui)).await;
        let agents = std::mem::take(&mut self.st.lock().unwrap().agents);
        for a in agents.into_values() {
            a.abort();
        }
        self.mgr.lock_all().await;
        spell::clear_custom();
        // Links to files handed to other apps end, and files picked from
        // them are let go (both only ever in memory).
        #[cfg(target_os = "android")]
        {
            droid::end_handed(true);
            droid::release_all_picked();
            file_apps::forget();
        }
        whisker_core::stores::shred_dir(&media_dir(self.mgr.data_dir()));
        {
            // The tag filter stays as it was (its control still shows it),
            // so the list after unlocking is the filtered one.
            let mut st = self.st.lock().unwrap();
            let tag_filter = st.tag_filter.take();
            *st = State { tag_filter, ..State::default() };
        }
        self.show_keyfiles();
        // Your emoji leave with the vault: from messages and the React menu.
        timeline::set_custom_emoji(Vec::new());
        self.show_quick_reactions();
        self.avatars.lock().unwrap().clear();
        self.ui(|u| {
            ui::with(|m| m.clear());
            u.set_recording(false);
            u.set_screen(0);
            u.set_current_account(s(""));
            u.set_current_room(s(""));
            u.set_current_room_name(s(""));
            u.set_current_account_name(s(""));
            u.set_status(s(""));
            u.set_draft(s(""));
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_pane(1);
            u.set_share_open(false);
            u.set_share_what(s(""));
        });
    }

    // ---- accounts and rooms ----

    async fn refresh_accounts(&self) {
        self.refresh_accounts_only().await;
        self.refresh_rooms().await;
    }

    async fn refresh_accounts_only(&self) {
        let own: HashSet<String> = self.mgr.accounts().await.into_iter().map(|a| a.user_id).collect();
        self.st.lock().unwrap().own_ids = own;
        let filter = self.st.lock().unwrap().tag_filter.clone();
        let list = self.mgr.accounts_tagged(filter.as_deref()).await;
        let tags: Vec<SharedString> = self.mgr.all_tags().await.iter().map(s).collect();

        let current = {
            let mut st = self.st.lock().unwrap();
            // Accounts come online one by one after unlock: until you pick
            // one, show the top one, even if another was ready first.
            let auto = !st.account_chosen && st.room.is_none() && list.first().map(|a| a.id) != st.account;
            if auto || st.account.is_none_or(|a| !list.iter().any(|x| x.id == a)) {
                st.account = list.first().map(|a| a.id);
                st.room = None;
            }
            st.account
        };
        self.note_account_vaults().await;
        self.sticker_vault_changed(false);
        let mut rows = Vec::new();
        for a in &list {
            let unread = self.account_unread(a.id).await;
            if let Some(m) = &a.avatar {
                self.fetch_avatars(a.id, [m.clone()]);
            }
            rows.push(AccountRow { a: a.clone(), unread });
        }
        let sel = current.and_then(|c| list.iter().find(|a| a.id == c)).cloned();
        let px = self.avatars.clone();
        self.ui(move |u| {
            ui::with(|m| {
                let items: Vec<AccountItem> = rows
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.a.display_name);
                        AccountItem {
                            id: s(r.a.id.to_string()),
                            name: s(&r.a.display_name),
                            user_id: s(&r.a.user_id),
                            tags: s(r.a.tags.iter().cloned().collect::<Vec<_>>().join(", ")),
                            is_agent: r.a.kind == AccountKind::Agent,
                            initial,
                            hue,
                            avatar: m.avatar(&r.a.avatar, &px),
                            unread: r.unread.min(999) as i32,
                        }
                    })
                    .collect();
                ui::sync_rows(&m.accounts, items, |a, b| a.id == b.id);
            });
            u.set_tags(ModelRc::new(VecModel::from(tags)));
            let (id, name, user) = match &sel {
                Some(a) => (a.id.to_string(), a.display_name.clone(), a.user_id.clone()),
                None => Default::default(),
            };
            u.set_current_account(s(id));
            u.set_current_account_name(s(name));
            u.set_current_account_user(s(user));
        });
    }

    /// Refreshes the room list soon, at most a few times a second.
    fn schedule_rooms(&self) {
        {
            let mut st = self.st.lock().unwrap();
            if st.refresh_pending {
                return;
            }
            st.refresh_pending = true;
        }
        let c = self.clone();
        self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            c.st.lock().unwrap().refresh_pending = false;
            c.refresh_rooms().await;
        });
    }

    /// The count by an account's picture: its rooms' unread, counted as
    /// the room list counts them (without the lock's hidden events, and
    /// rooms read here before the server says so, or open, as read). It
    /// counted the server's raw numbers, so hidden events kept it up after
    /// every room's dot had gone.
    async fn account_unread(&self, account: AccountId) -> u64 {
        let Some(client) = self.mgr.client(account).await else { return 0 };
        let (cleared, open) = {
            let st = self.st.lock().unwrap();
            let cleared: HashMap<OwnedRoomId, u64> = st.cleared.iter().filter(|((a, _), _)| *a == account).map(|((_, r), n)| (r.clone(), *n)).collect();
            (cleared, st.room.clone().filter(|_| st.account == Some(account)))
        };
        client
            .joined_rooms()
            .iter()
            .map(|r| {
                let n = whisker_core::secure::unread(r);
                let read = open.as_deref() == Some(r.room_id()) || cleared.get(r.room_id()).is_some_and(|c| *c == n);
                if read { 0 } else { n }
            })
            .sum()
    }

    /// The counts by the accounts' pictures, recounted with the room list:
    /// the shown account's from the list just built (`shown`), the others'
    /// only once they've synced since they were last counted (every
    /// account's rooms were walked again on each refresh).
    async fn refresh_account_counts(&self, shown: Option<(AccountId, u64)>) {
        let stale: Vec<AccountId> = std::mem::take(&mut self.st.lock().unwrap().counts_stale).into_iter().filter(|a| shown.is_none_or(|s| *a != s.0)).collect();
        let mut counts: HashMap<String, i32> = shown.iter().map(|(a, n)| (a.to_string(), (*n).min(999) as i32)).collect();
        for id in stale {
            counts.insert(id.to_string(), self.account_unread(id).await.min(999) as i32);
        }
        self.ui(move |_| {
            ui::with(|m| {
                for i in 0..m.accounts.row_count() {
                    let Some(mut row) = m.accounts.row_data(i) else { continue };
                    if let Some(n) = counts.get(row.id.as_str()).copied().filter(|n| *n != row.unread) {
                        row.unread = n;
                        m.accounts.set_row_data(i, row);
                    }
                }
            });
        });
    }

    async fn refresh_rooms(&self) {
        let (account, room, search, synced) = {
            let st = self.st.lock().unwrap();
            (st.account, st.room.clone(), st.room_search.to_lowercase(), st.account.is_some_and(|a| st.synced.contains(&a)))
        };
        let Some(account) = account else {
            self.ui(|u| {
                ui::with(|m| m.rooms.set_vec(Vec::new()));
                u.set_loading_rooms(false);
            });
            return;
        };
        let rooms = self.mgr.rooms(account).await;
        self.fetch_avatars(account, rooms.iter().filter_map(|r| r.avatar.clone()));

        let current = room.as_ref().and_then(|id| rooms.iter().find(|r| &r.room_id == id)).cloned();
        // A room being previewed isn't in the list.
        let previewing = self.st.lock().unwrap().preview.as_ref().filter(|(p, _)| Some(&p.room_id) == room.as_ref()).map(|(p, _)| p.clone());
        let cleared = {
            let mut st = self.st.lock().unwrap();
            // Forget a local "read" once the server's count moves on.
            st.cleared.retain(|(a, r), n| *a != account || rooms.iter().any(|x| &x.room_id == r && x.unread == *n));
            (st.cleared.clone(), st.fresh.clone())
        };
        let (cleared, fresh) = cleared;
        // This account's count, as `account_unread` counts it.
        let total: u64 = rooms
            .iter()
            .filter(|r| !r.invite)
            .map(|r| {
                let read = room.as_ref() == Some(&r.room_id) || cleared.get(&(account, r.room_id.clone())).is_some_and(|n| *n == r.unread);
                if read { 0 } else { r.unread }
            })
            .sum();
        let c = self.clone();
        self.spawn(async move { c.refresh_account_counts(Some((account, total))).await });
        let closed = self.st.lock().unwrap().closed_spaces.clone();
        let ordered = !self.mgr.room_order(account).await.is_empty();
        let lines = spaces::tree(&rooms, &closed, &search);
        let mut parts: Vec<spaces::Section> = lines.iter().map(|l| l.section).collect();
        parts.dedup();
        let headings = search.is_empty() && parts.len() > 1;
        let mut last = None;
        let mut rows: Vec<RoomRowData> = Vec::new();
        for line in lines {
            if headings && last != Some(line.section) {
                last = Some(line.section);
                rows.push(RoomRowData {
                    header: true,
                    section: line.section,
                    parent: None,
                    depth: 0,
                    space: false,
                    open: false,
                    pinned: false,
                    id: format!("§{}", line.section.title()),
                    name: line.section.title().to_uppercase(),
                    invite: false,
                    avatar: None,
                    preview: String::new(),
                    time: String::new(),
                    unread: 0,
                    quiet: 0,
                    encrypted: false,
                });
            }
            let (section, parent) = (line.section, line.parent.map(ToString::to_string));
            rows.push({
                let r = line.room;
                if r.is_space {
                    RoomRowData {
                        header: false,
                        section,
                        parent,
                        depth: line.depth,
                        space: true,
                        open: line.open,
                        pinned: r.pinned,
                        id: r.room_id.to_string(),
                        name: r.name.clone(),
                        invite: false,
                        avatar: r.avatar.clone(),
                        preview: match line.rooms {
                            1 => "1 room".into(),
                            n => format!("{n} rooms"),
                        },
                        time: String::new(),
                        unread: line.unread,
                        quiet: 0,
                        encrypted: false,
                    }
                } else {
                let preview = r
                    .latest
                    .as_ref()
                    .map(|l| {
                        if timeline::is_undecryptable(&l.body) {
                            "Encrypted message".to_owned()
                        } else {
                            format!("{}: {}", l.sender_label(), first_line(&l.body))
                        }
                    })
                    .unwrap_or_else(|| if r.encrypted { "Encrypted room".into() } else { String::new() });
                let read = room.as_ref() == Some(&r.room_id) || cleared.contains_key(&(account, r.room_id.clone()));
                RoomRowData {
                    header: false,
                    section,
                    parent,
                    depth: line.depth,
                    space: false,
                    open: false,
                    pinned: r.pinned,
                    id: r.room_id.to_string(),
                    name: r.name.clone(),
                    invite: r.invite,
                    avatar: r.avatar.clone(),
                    preview,
                    time: r.latest.as_ref().map(|l| fmt_when(l.ts)).unwrap_or_default(),
                    unread: if read { 0 } else { r.unread }.max(fresh.get(&(account, r.room_id.clone())).map_or(0, |f| f.len() as u64)),
                    quiet: if read { 0 } else { r.unread_messages },
                    encrypted: r.encrypted,
                }
                }
            });
        }
        self.st.lock().unwrap().room_shapes =
            rows.iter().map(|r| RoomShape { id: r.id.clone(), header: r.header, space: r.space, section: r.section, parent: r.parent.clone() }).collect();
        let (room_id, room_name, topic, invite) = match (current, previewing) {
            (Some(r), _) => (r.room_id.to_string(), r.name, r.topic.unwrap_or_default(), r.invite),
            (None, Some(p)) => (p.room_id.to_string(), p.name, p.topic.unwrap_or_default(), false),
            (None, None) => Default::default(),
        };
        let px = self.avatars.clone();
        self.ui(move |u| {
            ui::with(|m| {
                let items: Vec<RoomItem> = rows
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.name);
                        RoomItem {
                            id: s(&r.id),
                            name: s(&r.name),
                            invite: r.invite,
                            initial,
                            hue,
                            avatar: m.avatar(&r.avatar, &px),
                            preview: s(&r.preview),
                            time: s(&r.time),
                            unread: r.unread.min(999) as i32,
                            quiet: r.quiet.min(999) as i32,
                            encrypted: r.encrypted,
                            pinned: r.pinned,
                            depth: r.depth as i32,
                            space: r.space,
                            open: r.open,
                            header: r.header,
                        }
                    })
                    .collect();
                ui::sync_rows(&m.rooms, items, |a, b| a.id == b.id);
            });
            u.set_rooms_ordered(ordered);
            u.set_loading_rooms(!synced);
            u.set_current_room(s(room_id));
            u.set_current_invite(invite);
            u.set_current_room_name(s(room_name));
            u.set_current_room_topic(s(first_line(&topic)));
            u.set_current_room_topic_full(s(&topic));
        });
    }

    // ---- messages ----

    /// Builds display rows for a room's cached messages (thread replies
    /// left out: they show in the thread panel).
    async fn rows(&self, key: &RoomKey) -> Vec<MsgRow> {
        self.rows_for(key, None).await
    }

    /// Rows for the main timeline (`thread` None) or for one thread: its
    /// first message and the replies.
    async fn rows_for(&self, key: &RoomKey, thread: Option<&OwnedEventId>) -> Vec<MsgRow> {
        self.rows_sel(key, thread, Rows::All).await
    }

    /// [`rows_for`], building only the rows `sel` asks for: a new message
    /// needs the newest few, a changed one only itself. The main lock is
    /// held only to copy the room out and to look up each built row's
    /// pictures and marks, not while the whole room is sorted through: a
    /// busy room's every message, reaction and loaded picture rebuilt all
    /// of it with the lock held, and the window waited on it.
    async fn rows_sel(&self, key: &RoomKey, thread: Option<&OwnedEventId>, sel: Rows<'_>) -> Vec<MsgRow> {
        let client = self.mgr.client(key.0).await;
        let me: Option<OwnedUserId> = client.as_ref().and_then(|c| c.user_id().map(ToOwned::to_owned));
        let (show_events, dev_mode, show_hidden) = {
            let p = self.settings.lock().unwrap();
            (p.show_events || p.developer_mode, p.developer_mode, p.show_hidden)
        };
        let (mut msgs, reactions_raw, marks) = {
            let st = self.st.lock().unwrap();
            (
                st.messages.get(key).cloned().unwrap_or_default(),
                st.reactions.get(key).cloned().unwrap_or_default(),
                st.marks.get(key).cloned().unwrap_or_default(),
            )
        };
        // What each reply points at, from everything loaded (replies to
        // messages not shown here still say what they were; a hidden event
        // only when those are shown).
        let targets: HashSet<&OwnedEventId> = msgs.iter().filter_map(|m| m.reply_to.as_ref()).collect();
        let replied: HashMap<OwnedEventId, (String, String)> = msgs
            .iter()
            .filter(|o| targets.contains(&o.event_id) && (show_hidden || !o.is_hidden_event()))
            .map(|o| (o.event_id.clone(), (o.sender_label().to_owned(), first_line(&o.body).to_owned())))
            .collect();
        drop(targets);
        // Hidden events only with "Show hidden events" (developer mode
        // doesn't show them), and nothing about them otherwise: not in a
        // thread's count or its latest line either.
        msgs.retain(|m| if m.is_hidden_event() { show_hidden } else { !m.dev_only || dev_mode });
        // Thread replies: how many each thread has, and the newest.
        let mut threads: HashMap<OwnedEventId, (usize, String)> = HashMap::new();
        for m in &msgs {
            if let Some(root) = &m.thread {
                let t = threads.entry(root.clone()).or_default();
                t.0 += 1;
                let mut shown = m.clone();
                // Attachments hidden in Settings → Filters show as a line instead.
                filters::screen(&mut shown);
                t.1 = format!("{}: {}", shown.sender_label(), first_line(&shown.body));
            }
        }
        match thread {
            None => msgs.retain(|m| m.thread.is_none()),
            Some(root) => msgs.retain(|m| &m.event_id == root || m.thread.as_ref() == Some(root)),
        }
        drop_repeat_joins(&mut msgs);
        // Pin changes stay (as in Element): a click goes to the message.
        // They're the only notices about another message.
        if !show_events {
            msgs.retain(|m| !m.notice || m.reply_to.is_some());
        }
        let names: HashMap<&OwnedUserId, &str> = msgs.iter().map(|m| (&m.sender, m.sender_label())).collect();
        // Reactions per message: each emoji once, in the order first used.
        let mut reactions: HashMap<&OwnedEventId, Vec<(String, usize, bool, String)>> = HashMap::new();
        let mut counted = HashSet::new();
        for r in &reactions_raw {
            if !counted.insert((&r.target, &r.key, &r.sender)) {
                continue;
            }
            let list = reactions.entry(&r.target).or_default();
            let who = names.get(&r.sender).map(|n| n.to_string()).unwrap_or_else(|| r.sender.localpart().to_owned());
            match list.iter_mut().find(|x| x.0 == r.key) {
                Some(x) => {
                    x.1 += 1;
                    x.2 |= me.as_ref() == Some(&r.sender);
                    x.3 = format!("{}, {who}", x.3);
                }
                None => list.push((r.key.clone(), 1, me.as_ref() == Some(&r.sender), who)),
            }
        }
        // Each reader goes on the message they read up to, or (if that one
        // isn't shown, e.g. a hidden room event) the last one before it.
        let index: HashMap<&OwnedEventId, usize> = msgs.iter().enumerate().map(|(i, m)| (&m.event_id, i)).collect();
        let mut readers: HashMap<usize, Vec<(String, String, Option<OwnedMxcUri>)>> = HashMap::new();
        for mark in &marks {
            let at = index.get(&mark.event_id).copied().or_else(|| {
                let ts = mark.ts?;
                msgs.iter().rposition(|m| m.ts <= ts)
            });
            if let Some(i) = at {
                let name = mark.name.clone().unwrap_or_else(|| mark.user.localpart().to_owned());
                readers.entry(i).or_default().push((mark.user.to_string(), name, mark.avatar.clone()));
            }
        }
        let range = match sel {
            Rows::All => 0..msgs.len(),
            Rows::Tail(n) => msgs.len().saturating_sub(n)..msgs.len(),
            Rows::One(id) => match index.get(id) {
                Some(&i) => i..i + 1,
                None => return Vec::new(),
            },
        };
        let st = self.st.lock().unwrap();
        range
            .map(|i| {
                let m = &msgs[i];
                let prev = i.checked_sub(1).map(|p| &msgs[p]);
                let day = match prev {
                    Some(p) if local(p.ts).map(|t| t.date_naive()) == local(m.ts).map(|t| t.date_naive()) => String::new(),
                    _ => day_label(m.ts),
                };
                let first = !day.is_empty()
                    || m.reply_to.is_some()
                    || prev.is_none_or(|p| p.notice || p.sender != m.sender || i64::from(m.ts.get()) - i64::from(p.ts.get()) > 5 * 60 * 1000);
                let reply = m.reply_to.as_ref().map(|r| match replied.get(r) {
                    Some((name, text)) => (name.clone(), text.clone()),
                    None => match st.reply_cache.get(r) {
                        Some(Some((name, text))) => (name.clone(), first_line(text).to_owned()),
                        _ => ("↪".to_owned(), "an earlier message".to_owned()),
                    },
                });
                let mut item = m.clone();
                // Attachments hidden in Settings → Filters show as a line instead.
                filters::screen(&mut item);
                MsgRow {
                    picture: st.pictures.get(&m.event_id).cloned().flatten(),
                    picture_failed: matches!(st.pictures.get(&m.event_id), Some(None)),
                    picture_error: st.picture_errors.get(&m.event_id).cloned().unwrap_or_default(),
                    link_card: st.link_cards.get(&m.event_id).cloned(),
                    checked: st.checked.contains(&m.event_id),
                    bookmarked: Ctl::is_bookmarked(&st, key, &m.event_id),
                    frames: st.animations.get(&m.event_id).cloned(),
                    mine: me.as_ref() == Some(&m.sender),
                    first,
                    day,
                    reply,
                    readers: readers.remove(&i).unwrap_or_default(),
                    reactions: reactions.remove(&m.event_id).unwrap_or_default(),
                    poll: m.poll.as_ref().map(|p| {
                        let votes: Vec<&whisker_core::polls::Vote> = st.votes.get(key).map(|l| l.iter().filter(|v| v.poll == m.event_id).collect()).unwrap_or_default();
                        let t = whisker_core::polls::tally(p, &m.sender, &votes, me.as_ref());
                        ui::PollView {
                            options: p.answers.iter().enumerate().map(|(i, (id, text))| (id.clone(), text.clone(), t.counts[i], t.mine[i])).collect(),
                            voters: t.voters,
                            ended: t.ended,
                            disclosed: p.disclosed,
                            can_end: me.as_ref() == Some(&m.sender) && !t.ended,
                            max: p.max_selections,
                        }
                    }),
                    thread: if thread.is_none() { threads.remove(&m.event_id) } else { None },
                    trust: st.trust.get(&(key.0, m.sender.clone())).copied().unwrap_or_default(),
                    item,
                }
            })
            .collect()
    }

    /// Redraws the whole open room (on switching rooms or loading history).
    async fn show_messages(&self) {
        self.show_messages_counted().await;
    }

    /// Shows the rest of the open room's rows a few at a time, older ones
    /// going in above the ones already there.
    async fn grow_messages(&self, key: &RoomKey) {
        // Built once for all the steps (each step used to build the whole
        // room again); what changes meanwhile is drawn as it comes, and
        // once more at the end.
        let rows = self.rows(key).await;
        let mut stepped = false;
        loop {
            if self.current().as_ref() != Some(key) {
                return;
            }
            let total = self.show_rows(key, rows.clone()).await;
            let more = {
                let mut st = self.st.lock().unwrap();
                match st.row_limit {
                    Some(n) if n < total => {
                        st.row_limit = Some(n + ROWS_STEP);
                        true
                    }
                    _ => {
                        st.row_limit = None;
                        false
                    }
                }
            };
            if !more {
                // Anything that changed while opening.
                if stepped {
                    self.show_messages().await;
                }
                return;
            }
            stepped = true;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    /// Draws the open room; says how many rows it has in all (more than are
    /// drawn while it's still opening).
    async fn show_messages_counted(&self) -> usize {
        let Some(key) = self.current() else {
            self.ui(|_| {
                ui::with(|m| m.messages.set_vec(Vec::new()));
            });
            return 0;
        };
        let rows = self.rows(&key).await;
        self.show_rows(&key, rows).await
    }

    /// Draws `rows` (the open room's, as built) as [`show_messages_counted`].
    async fn show_rows(&self, key: &RoomKey, mut rows: Vec<MsgRow>) -> usize {
        let key = key.clone();
        // Only the window's rows (see `Win`).
        let (above, below) = {
            let mut st = self.st.lock().unwrap();
            let w = st.window.entry(key.clone()).or_default();
            w.cut(&mut rows, |r| &r.item.event_id);
            (w.above, w.below)
        };
        let total = rows.len();
        self.fetch_reply_targets(&key, &rows);
        if let Some(n) = self.st.lock().unwrap().row_limit
            && total > n
        {
            rows.drain(..total - n);
        }
        self.fetch_trust(key.0, rows.iter().filter(|r| !r.mine && !r.item.notice).map(|r| r.item.sender.clone()));
        self.fetch_avatars(
            key.0,
            rows.iter()
                .filter_map(|r| r.item.sender_avatar.clone())
                .chain(rows.iter().flat_map(|r| r.readers.iter().filter_map(|x| x.2.clone())))
                .chain(rows.iter().flat_map(|r| r.reactions.iter().filter_map(|x| ui::custom_reaction(&x.0))))
                .chain(rows.iter().flat_map(|r| ui::custom_emoji(&r.item).map(|(_, m)| m).collect::<Vec<_>>())),
        );
        let items: Vec<HistoryItem> = rows.iter().map(|r| r.item.clone()).collect();
        self.fetch_pictures(&key, &items);
        let (px, older) = (self.avatars.clone(), self.st.lock().unwrap().older.get(&key).cloned().flatten().is_some());
        let anchor_top = std::mem::take(&mut self.st.lock().unwrap().anchor_top);
        // Worked out here, not on the UI thread (it reads every message).
        let sigs: Vec<u64> = rows.iter().map(|r| ui::row_sig(r, &px)).collect();
        self.ui(move |u| {
            if anchor_top {
                u.set_anchor_top(true);
            }
            ui::with(|m| {
                let items = m.message_rows(&rows, &sigs, &px);
                ui::sync_rows(&m.messages, items, |a, b| a.id == b.id);
            });
            u.set_has_older(older && above == 0);
            u.set_has_above(above > 0);
            u.set_has_newer(below > 0);
        });
        total
    }

    /// Scrolled near the top of what's drawn, with loaded rows above it:
    /// the next ones are drawn there, then (once they're in place) as many
    /// of the newest drawn stop being drawn.
    async fn window_up(&self) {
        let Some(key) = self.current() else { return };
        {
            let mut st = self.st.lock().unwrap();
            if st.window_moving {
                return;
            }
            let Some(w) = st.window.get_mut(&key) else { return };
            if w.above == 0 {
                return;
            }
            w.shown = w.shown() + w.above.min(WINDOW_STEP);
            st.window_moving = true;
        }
        self.show_messages().await;
        self.trim_newest(&key).await;
        self.st.lock().unwrap().window_moving = false;
    }

    /// More than [`WINDOW`] drawn after going up: the newest drawn rows stop
    /// being drawn, a moment later so the rows that came in above are in
    /// place first (the view doesn't move).
    async fn trim_newest(&self, key: &RoomKey) {
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let mut st = self.st.lock().unwrap();
            let Some(w) = st.window.get_mut(key) else { return };
            if w.drawn.len() <= WINDOW {
                return;
            }
            w.end = Some(w.drawn[WINDOW - 1].clone());
            w.shown = WINDOW;
            st.anchor_top = true;
        }
        if self.current().as_ref() == Some(key) {
            self.show_messages().await;
        }
    }

    /// Scrolled near the bottom of what's drawn, with newer rows loaded but
    /// not drawn: the next ones are drawn, then as many of the oldest drawn
    /// stop being drawn.
    async fn window_down(&self) {
        let Some(key) = self.current() else { return };
        let rows = self.rows(&key).await;
        {
            let mut st = self.st.lock().unwrap();
            if st.window_moving {
                return;
            }
            let Some(w) = st.window.get_mut(&key) else { return };
            let Some(end) = w.end.as_ref().and_then(|e| rows.iter().position(|r| &r.item.event_id == e)) else { return };
            let k = (rows.len() - 1 - end).min(WINDOW_STEP);
            if k == 0 {
                return;
            }
            let last = end + k;
            w.end = (last + 1 < rows.len()).then(|| rows[last].item.event_id.clone());
            w.shown = w.shown() + k;
            st.anchor_top = true;
            st.window_moving = true;
        }
        self.show_messages().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        if let Some(w) = self.st.lock().unwrap().window.get_mut(&key) {
            w.shown = WINDOW;
        }
        if self.current().as_ref() == Some(&key) {
            self.show_messages().await;
        }
        self.st.lock().unwrap().window_moving = false;
    }

    /// Back to the newest messages (the ↓ button, or sending something).
    async fn jump_latest(&self) {
        let Some(key) = self.current() else { return };
        let was_back = self.st.lock().unwrap().window.remove(&key).is_some_and(|w| w.end.is_some());
        if was_back {
            self.show_messages().await;
        }
        self.ui(|u| u.set_stick_bottom(true));
    }

    /// Draws the rows around `target` (loaded, but maybe not drawn), so it
    /// can be scrolled to.
    async fn window_around(&self, key: &RoomKey, target: &OwnedEventId) {
        let rows = self.rows(key).await;
        let Some(at) = rows.iter().position(|r| &r.item.event_id == target) else { return };
        let mut st = self.st.lock().unwrap();
        let w = st.window.entry(key.clone()).or_default();
        if w.drawn.contains(target) {
            return;
        }
        let last = (at + WINDOW / 2).min(rows.len() - 1);
        w.end = (last + 1 < rows.len()).then(|| rows[last].item.event_id.clone());
        w.shown = WINDOW;
        st.anchor_top = true;
    }

    /// Fetches the messages that `rows` reply to and that aren't loaded, so
    /// the reply line can say who and what, then redraws.
    fn fetch_reply_targets(&self, key: &RoomKey, rows: &[MsgRow]) {
        let wanted: Vec<OwnedEventId> = {
            let mut st = self.st.lock().unwrap();
            let have: HashSet<OwnedEventId> = st.messages.get(key).map(|l| l.iter().map(|m| m.event_id.clone()).collect()).unwrap_or_default();
            // Newest replies first, a screenful at a time.
            let mut seen = HashSet::new();
            let wanted: Vec<OwnedEventId> = rows
                .iter()
                .rev()
                .filter_map(|r| r.item.reply_to.clone())
                .filter(|id| {
                    !have.contains(id)
                        && !st.reply_cache.contains_key(id)
                        && st.reply_failed.get(id).is_none_or(|t| t.elapsed() >= REPLY_RETRY)
                        && seen.insert(id.clone())
                })
                .take(30)
                .collect();
            for id in &wanted {
                st.reply_cache.insert(id.clone(), None);
            }
            wanted
        };
        if wanted.is_empty() {
            return;
        }
        let (c, key) = (self.clone(), key.clone());
        let locks = self.locks.load(std::sync::atomic::Ordering::SeqCst);
        self.spawn(async move {
            let Some(room) = c.mgr.client(key.0).await.and_then(|cl| cl.get_room(&key.1)) else { return };
            let mut found = false;
            for id in wanted {
                // The room was left: the rest can wait until it's open again.
                if c.current().as_ref() != Some(&key) {
                    let mut st = c.st.lock().unwrap();
                    if c.locks.load(std::sync::atomic::Ordering::SeqCst) == locks && st.reply_cache.get(&id) == Some(&None) {
                        st.reply_cache.remove(&id);
                    }
                    continue;
                }
                match timeline::message_text(&room, &id).await {
                    Ok(got) => {
                        let mut st = c.st.lock().unwrap();
                        // Locked meanwhile: decrypted text doesn't go back
                        // into memory, or onto the screen.
                        if c.locks.load(std::sync::atomic::Ordering::SeqCst) != locks {
                            return;
                        }
                        st.reply_cache.insert(id, Some(got));
                        found = true;
                    }
                    Err(e) => {
                        tracing::debug!("couldn't fetch the replied-to message {id}: {e:#}");
                        // Not "being fetched" for ever: tried again later.
                        let mut st = c.st.lock().unwrap();
                        if c.locks.load(std::sync::atomic::Ordering::SeqCst) == locks {
                            st.reply_cache.remove(&id);
                            st.reply_failed.insert(id, Instant::now());
                        }
                    }
                }
            }
            if found && c.current().as_ref() == Some(&key) {
                c.show_messages().await;
            }
        });
    }

    /// A click on a reply's line: scrolls to the message it answers,
    /// loading older history until it's there; one that isn't in this
    /// view (in a thread, say, or too far back) shows in a window of its own.
    async fn jump_to(&self, key: &RoomKey, room: &matrix_sdk::Room, target: OwnedEventId) {
        if self.scroll_to(key, &target).await {
            let id = target.to_string();
            return self.ui(move |u| u.set_jump_id(s(id)));
        }
        self.show_message_alone(room, target).await;
    }

    /// Loads (a few pages back at most) and draws the message `target` of
    /// the open room, ready to scroll to: whether it's there. The pages are
    /// drawn once, at the end, not one by one on the way.
    async fn scroll_to(&self, key: &RoomKey, target: &OwnedEventId) -> bool {
        let target = target.clone();
        let loaded = |c: &Self| c.st.lock().unwrap().messages.get(key).is_some_and(|l| l.iter().any(|m| m.event_id == target));
        if !loaded(self) && self.current().as_ref() == Some(key) && !self.take_walked(key, &target) {
            if let Some((_, room)) = self.current_room().await.filter(|(k, _)| k == key) {
                self.ui(|u| u.set_loading_history(true));
                for _ in 0..JUMP_LOOKS {
                    if self.current().as_ref() != Some(key) || !matches!(self.older_page(key, &room).await, Ok(true)) || loaded(self) {
                        break;
                    }
                }
                self.ui(|u| u.set_loading_history(false));
            }
        }
        if loaded(self) && self.current().as_ref() == Some(key) {
            // All of it drawn (a room that's still opening draws a few at a
            // time), then scrolled to if it's a row here.
            self.st.lock().unwrap().row_limit = None;
            self.window_around(key, &target).await;
            self.show_messages().await;
            return self.rows(key).await.iter().any(|r| r.item.event_id == target);
        }
        false
    }

    /// One more stretch of the open room's older history ([`GO_BACK_PAGE`]
    /// messages), kept but not drawn: whether there's more before it.
    async fn older_page(&self, key: &RoomKey, room: &matrix_sdk::Room) -> anyhow::Result<bool> {
        let Some(Some(token)) = self.st.lock().unwrap().older.get(key).cloned() else { return Ok(false) };
        let page = timeline::history(room, Some(token.clone()), GO_BACK_PAGE).await?;
        self.merge(key, page.items);
        self.merge_reactions(key, page.reactions);
        self.merge_votes(key, page.votes);
        self.forget_deleted(key, &page.gone);
        let next = page.older.filter(|t| *t != token);
        let mut st = self.st.lock().unwrap();
        st.older_failed.remove(key);
        st.older.insert(key.clone(), next.clone());
        Ok(next.is_some())
    }

    /// The pages the room's files search already went through, from the
    /// oldest message here back to `target`, added at once instead of
    /// asked for again one by one. Whether `target` is here now.
    fn take_walked(&self, key: &RoomKey, target: &OwnedEventId) -> bool {
        let pages: Vec<timeline::Page> = {
            let st = self.st.lock().unwrap();
            let Some(f) = st.files.as_ref().filter(|f| &f.key == key) else { return false };
            let Some(list) = st.messages.get(key) else { return false };
            let Some((from, to)) = walked_span(&f.walked, list, target) else { return false };
            f.walked[from..=to].to_vec()
        };
        let older = pages.last().and_then(|p| p.older.clone());
        for p in pages {
            self.merge(key, p.items);
            self.merge_reactions(key, p.reactions);
            self.merge_votes(key, p.votes);
            self.forget_deleted(key, &p.gone);
        }
        let mut st = self.st.lock().unwrap();
        // Unless trimming left a gap (then it's fetched afresh).
        if st.older.contains_key(key) {
            st.older_failed.remove(key);
            st.older.insert(key.clone(), older);
        }
        st.messages.get(key).is_some_and(|l| l.iter().any(|m| &m.event_id == target))
    }

    /// Loads older messages, page after page, until `m` is among them (a
    /// file far back, from the room's files), saying how far it's got;
    /// then draws the messages around it. Another "Go to", or leaving the
    /// room, stops it. Whether it got there.
    async fn go_back_to(&self, key: &RoomKey, room: &matrix_sdk::Room, m: &HistoryItem) -> bool {
        let run = {
            let mut st = self.st.lock().unwrap();
            st.going_back += 1;
            st.going_back
        };
        let target = m.event_id.clone();
        let loaded = |c: &Self| c.st.lock().unwrap().messages.get(key).is_some_and(|l| l.iter().any(|x| x.event_id == target));
        let when = day_label(m.ts);
        let mut pages = 0usize;
        self.ui(|u| u.set_loading_history(true));
        while !loaded(self) && !self.take_walked(key, &target) {
            if self.current().as_ref() != Some(key) || self.st.lock().unwrap().going_back != run || pages >= GO_BACK_PAGES {
                break;
            }
            match self.older_page(key, room).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    self.ui(|u| {
                        u.set_loading_history(false);
                        u.set_files_note(s(""));
                    });
                    self.status(format!("Couldn't go further back: {e:#}"));
                    return false;
                }
            }
            pages += 1;
            // Said in the files list too: on a phone it covers the chat.
            let at = self.st.lock().unwrap().messages.get(key).and_then(|l| l.first().map(|x| day_label(x.ts))).unwrap_or_default();
            let note = format!("Going back to {when}… (at {at})");
            self.status(note.clone());
            self.ui(move |u| u.set_files_note(s(note)));
        }
        self.ui(|u| {
            u.set_loading_history(false);
            u.set_files_note(s(""));
        });
        self.status("");
        loaded(self) && self.scroll_to(key, &m.event_id).await
    }

    /// Asks the server to delete our files from a message just deleted, in
    /// the background (anoncat; elsewhere there are none).
    fn delete_files(&self, room: &matrix_sdk::Room, files: Vec<String>) {
        if files.is_empty() {
            return;
        }
        let client = room.client();
        self.spawn(async move { whisker_core::anoncat::delete_files(&client, &files).await });
    }

    /// A message that isn't in the loaded part of the room, on its own.
    async fn show_message_alone(&self, room: &matrix_sdk::Room, target: OwnedEventId) {
        let locks = self.locks.load(std::sync::atomic::Ordering::SeqCst);
        let cached = self.st.lock().unwrap().reply_cache.get(&target).cloned().flatten();
        let got = match cached {
            Some(g) => Some(g),
            None => match timeline::message_text(room, &target).await {
                Ok(g) => {
                    let mut st = self.st.lock().unwrap();
                    // Locked while it was fetched: nothing is kept or shown.
                    if self.locks.load(std::sync::atomic::Ordering::SeqCst) != locks {
                        return;
                    }
                    st.reply_cache.insert(target.clone(), Some(g.clone()));
                    drop(st);
                    Some(g)
                }
                Err(e) => {
                    tracing::debug!("couldn't fetch the replied-to message {target}: {e:#}");
                    None
                }
            },
        };
        match got {
            Some((name, text)) => self.ui(move |u| {
                u.set_topic_title(s(format!("Message from {name}")));
                u.set_topic_blocks(ui::blocks(&text));
                u.set_topic_text(s(text));
                u.set_topic_open(true);
            }),
            None => self.status("Couldn't load that message: it may have been deleted, or your server doesn't have it."),
        }
    }

    /// Appends the newest message of the open room without redrawing the rest.
    async fn append_last(&self, key: &RoomKey) {
        // Scrolled back with newer rows not drawn: the new one isn't either.
        if self.st.lock().unwrap().window.get(key).is_some_and(|w| w.end.is_some()) {
            self.ui(|u| u.set_has_newer(true));
            return;
        }
        // The newest few, in the server's order: a message that came in
        // just after one sent here, but was said before it, goes above it.
        let tail = self.rows_sel(key, None, Rows::Tail(ORDER_TAIL)).await;
        let Some(last) = tail.last().cloned() else { return };
        self.fetch_avatars(key.0, last.item.sender_avatar.clone());
        self.fetch_pictures(key, std::slice::from_ref(&last.item));
        let px = self.avatars.clone();
        self.ui(move |_| {
            ui::with(|m| {
                let items: Vec<MessageItem> = tail.iter().map(|r| m.message(r, &px)).collect();
                let at: Vec<Option<usize>> = items.iter().map(|it| ui::index_of(&m.messages, &it.id)).collect();
                let n = m.messages.row_count();
                // From the first of them already shown, to the end.
                let first = at.iter().position(Option::is_some);
                let start = at.iter().flatten().min().copied();
                let fits = start.is_some_and(|s| (s..n).all(|i| m.messages.row_data(i).is_some_and(|r| items.iter().any(|it| it.id == r.id))));
                match (first, start) {
                    (Some(first), Some(start)) if fits => {
                        for (k, item) in items.into_iter().skip(first).enumerate() {
                            let i = start + k;
                            if i < m.messages.row_count() {
                                if m.messages.row_data(i).as_ref() != Some(&item) {
                                    m.messages.set_row_data(i, item);
                                }
                            } else {
                                m.messages.push(item);
                            }
                        }
                    }
                    _ => {
                        let Some(item) = items.into_iter().last() else { return };
                        match ui::index_of(&m.messages, &item.id) {
                            Some(i) => m.messages.set_row_data(i, item),
                            None => m.messages.push(item),
                        }
                    }
                }
            });
        });
    }

    /// Redraws one message of `key` if that room is open.
    fn update_message(&self, key: &RoomKey, id: &OwnedEventId) {
        let c = self.clone();
        let (key, id) = (key.clone(), id.clone());
        self.spawn(async move {
            if c.current().as_ref() != Some(&key) {
                return;
            }
            c.show_thread().await;
            let Some(row) = c.rows_sel(&key, None, Rows::One(&id)).await.pop() else { return };
            // Its picture too: a message that came undecryptable (a file sent
            // from another of our devices, before its key had come) is only
            // now a picture or video, and nothing else would fetch it until
            // the room was loaded again (it stayed a blank box till a restart).
            c.fetch_pictures(&key, std::slice::from_ref(&row.item));
            let px = c.avatars.clone();
            c.ui(move |_| {
                ui::with(|m| {
                    if let Some(i) = ui::index_of(&m.messages, row.item.event_id.as_str()) {
                        let item = m.message(&row, &px);
                        m.messages.set_row_data(i, item);
                    }
                });
            });
        });
    }

    /// A room being left lets go of what was scrolled back to: all but its
    /// newest messages, with their pictures, animations and link cards.
    /// Kept, days of a busy room stayed in memory (decoded pictures and
    /// every frame of every animation) until a new message happened to
    /// come there, and coming back drew all of it again.
    fn let_go(&self, key: &RoomKey) {
        let mut st = self.st.lock().unwrap();
        // Decoded pictures and animations are kept only for the last few
        // rooms left (coming back to one is instant); further back they're
        // decoded again from the cache when the room opens. Kept for every
        // room visited, memory grew with each one until lock.
        st.left_rooms.retain(|k| k != key);
        st.left_rooms.push_back(key.clone());
        while st.left_rooms.len() > PICTURES_KEPT_FOR {
            let Some(old) = st.left_rooms.pop_front() else { break };
            let ids: Vec<OwnedEventId> = st.messages.get(&old).map(|l| l.iter().map(|m| m.event_id.clone()).collect()).unwrap_or_default();
            for id in ids {
                st.pictures.remove(&id);
                st.animations.remove(&id);
            }
        }
        let Some(list) = st.messages.get_mut(key) else { return };
        if list.len() <= KEEP_PER_ROOM {
            return;
        }
        let gone: Vec<OwnedEventId> = list.drain(..list.len() - KEEP_PER_ROOM).map(|m| m.event_id).collect();
        Self::forget_shown(&mut st, key, &gone);
    }

    /// Messages dropped from a room's cache take their pictures,
    /// animations and link cards with them (trimmed without them, those
    /// stayed in memory until lock), and older history starts after a gap:
    /// fetched afresh when the room opens.
    fn forget_shown(st: &mut State, key: &RoomKey, gone: &[OwnedEventId]) {
        st.older.remove(key);
        for id in gone {
            st.pictures.remove(id);
            st.animations.remove(id);
            st.link_cards.remove(id);
            st.picture_tries.remove(id);
            st.picture_errors.remove(id);
            st.picture_failed_at.remove(id);
        }
    }

    /// Fetches a room's newest history again after messages may have been
    /// missed (see `ClientEvent::Gap`) and shows it if the room is open.
    /// If that fails, it's fetched again when the room is next opened.
    fn fill_gap(&self, key: RoomKey) {
        let c = self.clone();
        self.spawn(async move {
            let Some(room) = c.mgr.client(key.0).await.and_then(|cl| cl.get_room(&key.1)) else { return };
            let page = match timeline::history(&room, None, PAGE).await {
                Ok(p) => p,
                Err(e) => return tracing::info!("couldn't fetch {} again after a gap: {e:#}", key.1),
            };
            c.mgr.note_history(key.0, &key.1, &page.items);
            c.merge(&key, page.items);
            c.merge_reactions(&key, page.reactions);
            c.merge_votes(&key, page.votes);
            c.forget_deleted(&key, &page.gone);
            c.st.lock().unwrap().older.insert(key.clone(), page.older);
            if c.current().as_ref() == Some(&key) {
                c.show_messages().await;
            }
            c.refresh_rooms().await;
        });
    }

    /// Adds messages to a room's cache; returns how many were new.
    fn merge(&self, key: &RoomKey, items: Vec<HistoryItem>) -> usize {
        let mut st = self.st.lock().unwrap();
        // The open room keeps what was scrolled back to: trimming its
        // oldest would throw away the page just loaded, and scrolling up
        // would seem to stop.
        let open = st.account == Some(key.0) && st.room.as_ref() == Some(&key.1);
        let keep = if open { KEEP_OPEN_ROOM } else { KEEP_PER_ROOM };
        let list = st.messages.entry(key.clone()).or_default();
        let before = list.len();
        if let [one] = items.as_slice()
            && list.last().is_none_or(|l| l.ts <= one.ts)
            && !list.iter().rev().take(ORDER_TAIL * 4).any(|m| m.event_id == one.event_id)
        {
            // The usual case, one new message, the newest: added at the end,
            // without indexing and sorting the whole room. (A copy of one
            // sent here is near the end, among the newest.)
            list.extend(items);
        } else {
            let known: HashSet<OwnedEventId> = list.iter().map(|m| m.event_id.clone()).collect();
            // A message already here (one this device sent, shown at once
            // with this device's time) takes the server's time when its copy
            // comes: the order is the server's, not who saw what first.
            for new in items.iter().filter(|m| known.contains(&m.event_id)) {
                if let Some(m) = list.iter_mut().rev().find(|m| m.event_id == new.event_id) {
                    m.ts = new.ts;
                }
            }
            list.extend(items.into_iter().filter(|m| !known.contains(&m.event_id)));
            list.sort_by_key(|m| m.ts);
        }
        let added = list.len() - before;
        if list.len() > keep {
            let gone: Vec<OwnedEventId> = list.drain(..list.len() - keep).map(|m| m.event_id).collect();
            Self::forget_shown(&mut st, key, &gone);
        }
        added
    }

    /// New keys came for a room: messages shown as undecryptable there are
    /// fetched again (a burst of keys is handled once, shortly after).
    fn redecrypt(&self, key: RoomKey) {
        {
            let mut st = self.st.lock().unwrap();
            let locked = st.messages.get(&key).is_some_and(|l| l.iter().any(|m| timeline::is_undecryptable(&m.body)));
            if !locked || !st.redecrypting.insert(key.clone()) {
                return;
            }
        }
        let c = self.clone();
        self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            c.st.lock().unwrap().redecrypting.remove(&key);
            let Some(room) = c.mgr.client(key.0).await.and_then(|cl| cl.get_room(&key.1)) else { return };
            let Ok(page) = timeline::history(&room, None, PAGE).await else { return };
            c.mgr.note_history(key.0, &key.1, &page.items);
            c.forget_deleted(&key, &page.gone);
            let changed: Vec<OwnedEventId> = {
                let mut st = c.st.lock().unwrap();
                let Some(list) = st.messages.get_mut(&key) else { return };
                let mut changed = Vec::new();
                for new in page.items {
                    if let Some(old) = list.iter_mut().find(|m| m.event_id == new.event_id && timeline::is_undecryptable(&m.body))
                        && !timeline::is_undecryptable(&new.body)
                    {
                        changed.push(new.event_id.clone());
                        *old = new;
                    }
                }
                changed
            };
            for id in &changed {
                c.update_message(&key, id);
            }
            if !changed.is_empty() {
                c.refresh_rooms().await;
            }
        });
    }

    fn merge_reactions(&self, key: &RoomKey, new: Vec<timeline::Reaction>) {
        let mut st = self.st.lock().unwrap();
        let list = st.reactions.entry(key.clone()).or_default();
        let mut have: HashSet<OwnedEventId> = list.iter().map(|x| x.event_id.clone()).collect();
        for r in new {
            if have.insert(r.event_id.clone()) {
                list.push(r);
            }
        }
    }

    fn merge_votes(&self, key: &RoomKey, new: Vec<whisker_core::polls::Vote>) {
        let mut st = self.st.lock().unwrap();
        let list = st.votes.entry(key.clone()).or_default();
        for v in new {
            if !list.iter().any(|x| x.event_id == v.event_id) {
                list.push(v);
            }
        }
    }

    async fn select_account(&self, id: String) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        if let Some(left) = self.current().filter(|k| k.0 != id) {
            self.let_go(&left);
        }
        {
            let mut st = self.st.lock().unwrap();
            st.account_chosen = true;
            if st.account == Some(id) {
                return;
            }
            st.account = Some(id);
            st.room = None;
            st.reply_to = None;
            release_pending(std::mem::take(&mut st.pending_files));
            st.editing = None;
            st.explore = Default::default();
        }
        self.ui(|u| {
            ui::with(|m| m.messages.set_vec(Vec::new()));
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_public_rooms(ModelRc::default());
            u.set_exploring(false);
        });
        // The room list first: that's what the click was for.
        self.refresh_rooms().await;
        self.refresh_accounts_only().await;
    }

    fn cycle_tag(&self, current: String) {
        let c = self.clone();
        self.spawn(async move {
            let tags: Vec<String> = c.mgr.all_tags().await.into_iter().collect();
            let next = if current.is_empty() {
                tags.first().cloned()
            } else {
                tags.iter().position(|t| *t == current).and_then(|i| tags.get(i + 1).cloned())
            };
            c.st.lock().unwrap().tag_filter = next.clone();
            let label = next.unwrap_or_default();
            c.ui(move |u| u.set_tag_filter(s(label)));
            c.refresh_accounts().await;
        });
    }

    async fn search_rooms(&self, q: String) {
        self.st.lock().unwrap().room_search = q;
        self.refresh_rooms().await;
    }

    /// The note about elliptic curves goes away for the open room (until
    /// Whisker restarts).
    fn hide_ecc_note(&self) {
        let Some(key) = self.current() else { return };
        self.st.lock().unwrap().ecc_hidden.insert(key);
        self.ui(|u| u.set_current_room_ecc_only(false));
    }

    /// The "this device isn't verified" line goes away for the open
    /// account (until Whisker restarts).
    fn hide_device_note(&self) {
        let Some((account, _)) = self.current() else { return };
        self.st.lock().unwrap().device_note_hidden.insert(account);
        self.ui(|u| u.set_current_device_unverified(false));
    }

    /// Adds a room to the open space, or takes it out.
    async fn space_child(&self, id: String, add: bool) {
        let Some((_, space)) = self.current_room().await else { return };
        let Ok(child) = OwnedRoomId::try_from(id) else { return };
        match whisker_core::rooms::set_space_child(&space.client(), &space, &child, add).await {
            Ok(()) => {
                self.open_room_info().await;
                self.refresh_rooms().await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    /// Turns encryption on in the open room (for good), then shows its
    /// info again.
    async fn room_encrypt(&self) {
        let Some((_, room)) = self.current_room().await else { return };
        match room.enable_encryption().await {
            Ok(()) => self.status("Encryption is on in this room: new messages are encrypted. Earlier ones stay as they were."),
            Err(e) => self.status(format!("Couldn't turn encryption on: {e}")),
        }
        self.open_room_info().await;
    }

    /// Moves the open chat to a new one with the post-quantum lock, and
    /// opens that.
    /// A member's changed post-quantum identity accepted, as compared.
    async fn accept_pq_identity(&self, user: String, identity: String) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        match whisker_core::secure::accept_identity(&client, &user, &identity) {
            Ok(true) => self.status(format!("Accepted {user}'s new post-quantum identity: their devices under it get padlocked messages again.")),
            Ok(false) => self.status("That identity is no longer the one waiting; look again."),
            Err(e) => self.status(format!("Couldn't accept it: {e:#}")),
        }
        self.open_room_info().await;
    }

    async fn move_to_pq(&self) {
        let Some((_, room)) = self.current_room().await else { return };
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        self.ui(|u| u.set_moving_pq(true));
        let r = whisker_core::rooms::move_to_pq(&client, &room).await;
        self.ui(|u| u.set_moving_pq(false));
        match r {
            Ok(new) => {
                self.status("Moved: everyone was invited to the new chat with the post-quantum lock, and told so in the old one.");
                self.select_room(new.room_id().to_string()).await;
            }
            Err(e) => self.status(format!("Couldn't move it: {e:#}")),
        }
    }

    /// Messages in the open room go without the post-quantum lock (other
    /// apps can read them), or with it again.
    fn set_pq_off(&self, off: bool) {
        let Some((_, room_id)) = self.current() else { return };
        whisker_core::secure::set_lock_off(&room_id, off);
        self.ui(move |u| u.set_pq_off(off));
        self.status(if off {
            "Messages here now go without the post-quantum lock (only the usual encryption), so other apps can read them. Tap the padlock to lock them again; it's on again after a restart."
        } else {
            "Messages here have the post-quantum lock again."
        });
    }

    /// Seals messages in the open room (made without the lock), or stops.
    async fn set_seal_on(&self, on: bool) {
        let Some((account, room_id)) = self.current() else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = client.get_room(&room_id) else { return };
        if let Err(e) = whisker_core::secure::set_lock_on(&room, on) {
            self.status(format!("Couldn't change the lock: {e:#}"));
            return;
        }
        self.ui(move |u| u.set_seal_on(on));
        if on {
            self.status("Your messages here now have the post-quantum lock too. Only Whisker can read them: other apps show nothing, and Whisker users read them once their Whisker has seen your key (you need to be online once after that).");
            let r = room.clone();
            self.spawn(async move {
                if let Err(e) = whisker_core::secure::announce(&r).await {
                    tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                }
            });
        } else {
            self.status("Your messages here go with the usual encryption only again, so other apps can read them.");
        }
    }

    async fn select_room(&self, id: String) {
        let Ok(room_id) = OwnedRoomId::try_from(id) else { return };
        self.end_preview();
        self.st.lock().unwrap().row_limit = None;
        // A video playing in the room being left stops.
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        player::stop(&self.ui);
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = client.get_room(&room_id) else { return };
        let key = (account, room_id.clone());
        if let Some(left) = self.current().filter(|k| *k != key) {
            self.let_go(&left);
        }
        // A post-quantum room: this device's key is said there (once), so
        // the others can hand it the room's secrets.
        if room.state() == matrix_sdk::RoomState::Joined {
            let r = room.clone();
            self.spawn(async move {
                if let Err(e) = whisker_core::secure::announce(&r).await {
                    tracing::info!("couldn't announce this device's post-quantum key: {e:#}");
                }
                if let Err(e) = whisker_core::secure::catch_up(&r).await {
                    tracing::info!("couldn't hand earlier post-quantum room secrets out: {e:#}");
                }
            });
        }
        let joined = room.state() == matrix_sdk::RoomState::Joined;
        let pq = joined && whisker_core::secure::kind(&room).await.pq;
        let off = whisker_core::secure::lock_off(&room_id);
        let encrypted = room.latest_encryption_state().await.map(|e| e.is_encrypted()).unwrap_or(false);
        let ecc_only = joined && encrypted && !pq && !self.st.lock().unwrap().ecc_hidden.contains(&key);
        let can_seal = joined && encrypted && !pq;
        let seal_on = can_seal && whisker_core::secure::lock_on(&room);
        let direct = room.is_direct().await.unwrap_or(false) && room.joined_members_count() + room.invited_members_count() <= 2;
        // Your other devices send this one no keys while it isn't verified:
        // a quiet line says so (asked off the room's way, it may ask the
        // server).
        if !self.st.lock().unwrap().device_note_hidden.contains(&account) {
            let me = self.clone();
            let c = client.clone();
            self.spawn(async move {
                let unverified = whisker_core::verify::known_identity(&c).await == Some(true) && whisker_core::verify::own_session(&c).await == 1;
                me.ui(move |u| u.set_current_device_unverified(unverified));
            });
        } else {
            self.ui(|u| u.set_current_device_unverified(false));
        }
        self.ui(move |u| {
            u.set_current_room_pq(pq);
            u.set_pq_off(off);
            u.set_current_room_can_seal(can_seal);
            u.set_seal_on(seal_on);
            u.set_current_room_ecc_only(ecc_only);
            u.set_current_room_direct(direct);
        });
        // An invitation opens as a card with Accept / Decline.
        if room.state() == matrix_sdk::RoomState::Invited {
            {
                let mut st = self.st.lock().unwrap();
                st.room = Some(room_id.clone());
                st.reply_to = None;
                release_pending(std::mem::take(&mut st.pending_files));
                st.editing = None;
            }
            let from = match room.invite_details().await {
                Ok(i) => i.inviter.map(|m| m.display_name().unwrap_or(m.user_id().as_str()).to_owned()).unwrap_or_else(|| i.inviter_id.to_string()),
                Err(_) => String::new(),
            };
            self.ui(move |u| {
                u.set_current_invite(true);
                u.set_invite_from(s(from));
                u.set_loading_history(false);
            });
            self.refresh_rooms().await;
            return self.show_messages().await;
        }
        self.ui(|u| u.set_current_invite(false));
        // A room whose creation event isn't here yet (just made or joined
        // elsewhere): the server says whether it's a space, or a space
        // opened as a chat.
        if room.create_content().is_none() {
            timeline::check_room_type(&room).await;
        }
        // A space opens (double-clicked; a click only folds it) as a page
        // of its rooms, unfolded in the list.
        if timeline::is_space(&room) {
            {
                let mut st = self.st.lock().unwrap();
                st.closed_spaces.remove(&room_id);
                st.room = Some(room_id.clone());
                st.reply_to = None;
                release_pending(std::mem::take(&mut st.pending_files));
                st.editing = None;
                st.thread = None;
            }
            self.ui(|u| {
                ui::with(|m| m.messages.set_vec(Vec::new()));
                u.set_current_space(true);
                u.set_thread_open(false);
                u.set_loading_history(false);
                u.set_reply_to(s(""));
                u.set_pending_files(ModelRc::default());
                u.set_editing(s(""));
                u.set_space_status(s(""));
            });
            self.refresh_rooms().await;
            return self.show_space(&key, &room).await;
        }
        self.ui(|u| u.set_current_space(false));
        // Where you'd read up to, before opening it marks it read.
        let read = timeline::own_read(&room).await;
        {
            let mut st = self.st.lock().unwrap();
            match read {
                Some(r) => st.last_read.insert(key.clone(), r),
                None => st.last_read.remove(&key),
            };
        }
        self.ui(|u| {
            u.set_last_read_id(s(""));
            u.set_last_read_seen(false);
        });
        // Encrypted rooms need the full member list before the first send;
        // fetch it now so pressing Enter doesn't wait for it.
        if room.encryption_state().is_encrypted() {
            let r = room.clone();
            let (c, k) = (self.clone(), key.clone());
            tokio::spawn(async move {
                let started = Instant::now();
                if r.sync_members().await.is_ok() {
                    tracing::debug!(room = %r.room_id(), ms = started.elapsed().as_millis() as u64, "members fetched ahead of sending");
                    // Read receipts are looked up per member: again, now
                    // that all of them are known.
                    if c.current().as_ref() == Some(&k) {
                        c.schedule_marks(k);
                    }
                }
            });
        }
        {
            let mut st = self.st.lock().unwrap();
            st.room = Some(room_id.clone());
            st.reply_to = None;
            release_pending(std::mem::take(&mut st.pending_files));
            st.editing = None;
            st.checked.clear();
            st.thread = None;
            st.row_limit = Some(ROWS_FIRST);
            st.window.remove(&key);
        }
        let pins = room.pinned_event_ids().map_or(0, |v| v.len()) as i32;
        self.ui(move |u| {
            u.set_current_pins(pins);
            u.set_thread_open(false);
            u.set_loading_history(true);
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_checked_count(0);
            u.set_stick_bottom(true);
        });
        // What we already have goes up first; the rest follows.
        self.show_messages().await;
        self.show_typing(&key).await;
        self.schedule_marks(key.clone());
        // Can our account kick or ban here, and delete others' messages?
        // (Only the second shows Delete on their messages.)
        let (can_moderate, can_delete_others) = match (room.power_levels().await, client.user_id()) {
            (Ok(pl), Some(me)) => (pl.user_can_kick(me) || pl.user_can_ban(me), pl.user_can_redact_event_of_other(me)),
            _ => (false, false),
        };
        let files_go = whisker_core::anoncat::deletes_files(&client);
        self.ui(move |u| {
            u.set_can_moderate(can_moderate);
            u.set_can_delete_others(can_delete_others);
            u.set_files_deleted_too(files_go);
        });
        self.refresh_rooms().await;

        let fetched = self.st.lock().unwrap().older.contains_key(&key);
        if !fetched {
            match timeline::history(&room, None, PAGE).await {
                Ok(page) => {
                    self.mgr.note_history(account, &room_id, &page.items);
                    self.merge(&key, page.items);
                    self.merge_reactions(&key, page.reactions);
                    self.merge_votes(&key, page.votes);
                    self.forget_deleted(&key, &page.gone);
                    self.st.lock().unwrap().older.insert(key.clone(), page.older);
                    if self.current().as_ref() == Some(&key) {
                        self.show_messages().await;
                    }
                }
                // A server in the room being down mustn't fill the status
                // line: new messages still come with syncing, and it's
                // tried again next time the room opens.
                Err(e) => tracing::info!("couldn't load history of {room_id}: {e:#}"),
            }
        }
        self.ui(|u| u.set_loading_history(false));
        // The history brought more members (and their receipts) with it.
        self.schedule_marks(key.clone());
        self.grow_messages(&key).await;
        self.show_last_read(&key).await;
        self.mark_read(&key).await;
    }

    /// The row of `key`'s loaded messages that its last read falls on: the
    /// message itself, or the last one shown before its time (it may have
    /// been a reaction or something else not shown). `Err` when that's
    /// older than all that's loaded; `Ok(None)` when it's the newest (all
    /// read) or there's no last read.
    async fn last_read_row(&self, key: &RoomKey) -> Result<Option<OwnedEventId>, ()> {
        let Some((id, ts)) = self.st.lock().unwrap().last_read.get(key).cloned() else { return Ok(None) };
        let rows = self.rows(key).await;
        let Some(newest) = rows.last() else { return Ok(None) };
        if newest.item.event_id == id || ts.is_some_and(|t| newest.item.ts <= t) {
            return Ok(None);
        }
        if let Some(r) = rows.iter().find(|r| r.item.event_id == id) {
            return Ok(Some(r.item.event_id.clone()));
        }
        match ts {
            Some(t) if rows.first().is_some_and(|r| r.item.ts <= t) => Ok(rows.iter().rev().find(|r| r.item.ts <= t).map(|r| r.item.event_id.clone())),
            _ => Err(()),
        }
    }

    /// Marks where you'd read the open room up to (a "New" line under that
    /// message), with a button to jump there while it's out of view.
    async fn show_last_read(&self, key: &RoomKey) {
        let id = match self.last_read_row(key).await {
            Ok(None) => return,
            Ok(Some(row)) => row.to_string(),
            // Further back than what's loaded: the button fetches it.
            Err(()) => match self.st.lock().unwrap().last_read.get(key) {
                Some((id, _)) => id.to_string(),
                None => return,
            },
        };
        if self.current().as_ref() == Some(key) {
            self.ui(move |u| u.set_last_read_id(s(id)));
        }
    }

    /// "Jump to last read": fetches older messages until it's loaded, draws
    /// the rows around it, and scrolls there.
    async fn jump_last_read(&self) {
        let Some(key) = self.current() else { return };
        let mut row = self.last_read_row(&key).await;
        for _ in 0..JUMP_LOOKS {
            if row.is_ok() {
                break;
            }
            let more = self.st.lock().unwrap().older.get(&key).cloned().flatten().is_some();
            if !more || self.current().as_ref() != Some(&key) {
                break;
            }
            self.fetch_older().await;
            row = self.last_read_row(&key).await;
        }
        let Ok(Some(row)) = row else {
            self.ui(|u| u.set_last_read_seen(true));
            return self.status("Couldn't reach where you last read: it's further back than the server gives.");
        };
        self.st.lock().unwrap().row_limit = None;
        self.window_around(&key, &row).await;
        self.show_messages().await;
        let id = row.to_string();
        self.ui(move |u| {
            u.set_stick_bottom(false);
            u.set_last_read_id(s(id.clone()));
            u.set_jump_id(s(id));
        });
    }

    /// Clears a room's unread badge now and tells the server (privately).
    async fn mark_read(&self, key: &RoomKey) {
        if let Some(n) = self.mgr.rooms(key.0).await.iter().find(|r| r.room_id == key.1).map(|r| r.unread) {
            self.st.lock().unwrap().cleared.insert(key.clone(), n);
        }
        self.st.lock().unwrap().fresh.remove(key);
        self.refresh_rooms().await;
        if let Err(e) = self.mgr.mark_read(key.0, &key.1).await {
            tracing::debug!("read receipt failed: {e}");
        }
    }

    async fn account_menu(&self, action: String, id: String) {
        let Ok(aid) = id.parse::<AccountId>() else { return };
        match action.as_str() {
            // "move:N" comes from dragging an account N places.
            a if a == "up" || a == "down" || a.starts_with("move:") => {
                let delta = match a {
                    "up" => -1,
                    "down" => 1,
                    _ => a[5..].parse().unwrap_or(0),
                };
                if let Err(e) = self.mgr.move_account(aid, delta).await {
                    self.status(format!("{e:#}"));
                }
            }
            "settings" => self.open_settings(format!("account:{id}")).await,
            "ai" => self.open_settings(format!("ai:{id}")).await,
            _ => {}
        }
    }

    /// A room or space dropped `dy` pixels from where it was in the list.
    async fn move_room(&self, id: String, dy: f32) {
        self.move_room_by(id, Some(dy), 0).await;
    }

    /// Moves a room or space next to another of its group (People, Rooms,
    /// spaces, or the rooms of one space) and keeps that order, in the
    /// vault only.
    async fn move_room_by(&self, id: String, offset: Option<f32>, step: i32) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let shapes = self.st.lock().unwrap().room_shapes.clone();
        let Some(from) = shapes.iter().position(|r| r.id == id && !r.header) else { return };
        let Some((to, after)) = move_target(&shapes, from, offset, step) else {
            if offset.is_some_and(|d| d.abs() > 30.0) {
                self.status("Rooms move within their own part of the list (People, Rooms, Spaces, or one space's rooms).");
            }
            return;
        };
        let next_to = shapes[to].id.clone();
        // The whole list as it's sorted now, with the room moved.
        let mut order: Vec<String> = self.mgr.rooms(account).await.into_iter().filter(|r| !r.invite).map(|r| r.room_id.to_string()).collect();
        order.retain(|r| r != &id);
        let Some(at) = order.iter().position(|r| r == &next_to) else { return };
        order.insert(if after { at + 1 } else { at }, id);
        if let Err(e) = self.mgr.set_room_order(account, order).await {
            self.status(format!("Couldn't keep that order: {e:#}"));
        }
        self.refresh_rooms().await;
    }

    async fn room_menu(&self, action: String, id: String) {
        match action.as_str() {
            "move-up" => return self.move_room_by(id, None, -1).await,
            "move-down" => return self.move_room_by(id, None, 1).await,
            "sort-recent" => {
                let account = self.st.lock().unwrap().account;
                if let Some(account) = account {
                    let _ = self.mgr.set_room_order(account, Vec::new()).await;
                }
                return self.refresh_rooms().await;
            }
            _ => {}
        }
        let Ok(room_id) = OwnedRoomId::try_from(id) else { return };
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(room) = self.mgr.client(account).await.and_then(|c| c.get_room(&room_id)) else {
            // A space's room you haven't joined: only its address.
            if action == "copy" {
                let link = format!("https://matrix.to/#/{room_id}");
                self.ui(move |u| u.invoke_copy_text(s(link)));
            }
            return;
        };
        let key = (account, room_id.clone());
        match action.as_str() {
            "toggle" => {
                {
                    let mut st = self.st.lock().unwrap();
                    if !st.closed_spaces.remove(&room_id) {
                        st.closed_spaces.insert(room_id);
                    }
                }
                self.refresh_rooms().await;
            }
            "pin" | "unpin" => match room.set_is_favourite(action == "pin", None).await {
                Ok(()) => self.schedule_rooms(),
                Err(e) => self.status(format!("Couldn't change pin: {e}")),
            },
            "accept" => {
                self.status("Joining…");
                match whisker_core::rooms::accept_invite(&room).await {
                    Ok(()) => {
                        timeline::check_room_type(&room).await;
                        self.status("");
                        self.select_room(room_id.to_string()).await;
                    }
                    Err(e) => self.status(format!("Couldn't join: {e:#}")),
                }
            }
            "read" => self.mark_read(&key).await,
            "info" => {
                if self.current().as_ref() != Some(&key) {
                    self.select_room(room_id.to_string()).await;
                }
                self.open_room_info().await;
            }
            "copy" => {
                let link = match room.canonical_alias() {
                    Some(a) => a.to_string(),
                    None => format!("https://matrix.to/#/{room_id}"),
                };
                self.ui(move |u| u.invoke_copy_text(s(link)));
            }
            "leave" => {
                let name = timeline::room_name(&room).await;
                match room.leave().await {
                    Ok(()) => {
                        {
                            let mut st = self.st.lock().unwrap();
                            if st.room.as_ref() == Some(&room_id) {
                                st.room = None;
                            }
                        }
                        self.status(format!("Left {name}"));
                        self.show_messages().await;
                        self.refresh_rooms().await;
                    }
                    Err(e) => self.status(format!("Couldn't leave: {e}")),
                }
            }
            _ => {}
        }
    }

    async fn explore_search(&self, server: String, query: String) {
        self.st.lock().unwrap().explore = (server.trim().to_owned(), query.trim().to_owned(), None, Vec::new());
        self.explore_page().await;
    }

    async fn explore_more(&self) {
        if self.st.lock().unwrap().explore.2.is_some() {
            self.explore_page().await;
        }
    }

    async fn explore_page(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let (server, query, since, _) = self.st.lock().unwrap().explore.clone();
        self.ui(|u| {
            u.set_explore_busy(true);
            u.set_explore_status(s("Searching…"));
        });
        let res = whisker_core::rooms::public_rooms(&client, &server, &query, since).await;
        let status = match res {
            Ok((rooms, next)) => {
                self.fetch_avatars(account, rooms.iter().filter_map(|r| r.avatar.clone()));
                let mut st = self.st.lock().unwrap();
                st.explore.2 = next;
                st.explore.3.extend(rooms);
                if st.explore.3.is_empty() { "No public rooms found.".to_owned() } else { String::new() }
            }
            Err(e) => format!("Couldn't load the directory: {e:#}"),
        };
        self.ui(move |u| {
            u.set_explore_busy(false);
            u.set_explore_status(s(status));
        });
        self.show_explore().await;
    }

    /// Redraws the public room list (also after avatars arrive).
    async fn show_explore(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let (rooms, more) = {
            let st = self.st.lock().unwrap();
            (st.explore.3.clone(), st.explore.2.is_some())
        };
        let joined: HashSet<OwnedRoomId> = client.joined_rooms().iter().map(|r| r.room_id().to_owned()).collect();
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<PublicItem> = ui::with(|m| {
                rooms
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.name);
                        PublicItem {
                            id: s(r.room_id.as_str()),
                            name: s(&r.name),
                            alias: s(r.alias.clone().unwrap_or_default()),
                            topic: s(first_line(r.topic.as_deref().unwrap_or_default())),
                            members: s(format!("{} members", r.members)),
                            initial,
                            hue,
                            avatar: m.avatar(&r.avatar, &px),
                            joined: joined.contains(&r.room_id),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_public_rooms(ModelRc::new(VecModel::from(items)));
            u.set_explore_has_more(more);
        });
    }

    async fn explore_join(&self, target: String) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let joined_id = OwnedRoomId::try_from(target.trim()).ok().filter(|id| client.get_room(id).is_some_and(|r| r.state() == matrix_sdk::RoomState::Joined));
        let room_id = match joined_id {
            Some(id) => id,
            None => {
                self.ui(|u| {
                    u.set_explore_busy(true);
                    u.set_explore_status(s("Joining…"));
                });
                let r = timeline::join(&client, &target).await;
                self.ui(|u| u.set_explore_busy(false));
                match r {
                    Ok(room) => room.room_id().to_owned(),
                    Err(e) => {
                        let m = format!("Couldn't join: {e:#}");
                        return self.ui(move |u| u.set_explore_status(s(m)));
                    }
                }
            }
        };
        self.ui(|u| {
            u.set_explore_status(s(""));
            u.set_exploring(false);
            u.set_pane(2);
            u.set_stick_bottom(true);
        });
        self.select_room(room_id.to_string()).await;
    }

    /// Shows a room (`!id` or `#alias`) without joining it: its name, topic
    /// and, when its history is open to anyone, its newest messages, with a
    /// Join button where the message box goes. `via`: servers that know it.
    async fn open_preview(&self, target: String, via: Vec<String>) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let joined = |id: &OwnedRoomId| client.get_room(id).is_some_and(|r| r.state() == matrix_sdk::RoomState::Joined);
        let from = {
            let exploring = self.read(|u| u.get_exploring()).await.unwrap_or(false);
            if exploring { PreviewFrom::Explore } else { PreviewFrom::Room(self.st.lock().unwrap().room.clone()) }
        };
        let show_room = |id: OwnedRoomId| {
            self.ui(|u| {
                u.set_exploring(false);
                u.set_pane(2);
                u.set_stick_bottom(true);
            });
            self.select_room(id.to_string())
        };
        if let Ok(id) = OwnedRoomId::try_from(target.trim())
            && joined(&id)
        {
            return show_room(id).await;
        }
        let say = |m: String| {
            self.ui(move |u| {
                u.set_explore_status(s(&m));
                u.set_space_status(s(&m));
            })
        };
        say("Looking at the room…".into());
        let via = via.iter().filter_map(|v| matrix_sdk::ruma::OwnedServerName::try_from(v.as_str()).ok()).collect();
        let p = match whisker_core::rooms::preview(&client, &target, via).await {
            Ok(p) => p,
            Err(e) => return say(format!("Couldn't preview it: {e:#}")),
        };
        say(String::new());
        if joined(&p.room_id) {
            return show_room(p.room_id).await;
        }
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        player::stop(&self.ui);
        self.end_preview();
        let key = (account, p.room_id.clone());
        let info = [
            Some(match p.members {
                1 => "1 member".to_owned(),
                n => format!("{n} members"),
            }),
            p.alias.clone(),
            p.encrypted.then(|| "encrypted".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let note = p.note.clone().unwrap_or_default();
        let (id, name, topic) = (p.room_id.to_string(), p.name.clone(), p.topic.clone().unwrap_or_default());
        {
            let mut st = self.st.lock().unwrap();
            st.room = Some(p.room_id.clone());
            st.reply_to = None;
            release_pending(std::mem::take(&mut st.pending_files));
            st.editing = None;
            st.thread = None;
            st.messages.insert(key.clone(), p.messages.clone());
            st.reactions.insert(key, p.reactions.clone());
            st.preview = Some((p, from));
        }
        self.ui(move |u| {
            u.set_exploring(false);
            u.set_pane(2);
            u.set_current_space(false);
            u.set_current_invite(false);
            u.set_current_preview(true);
            u.set_preview_info(s(info));
            u.set_preview_note(s(note));
            u.set_preview_busy(false);
            u.set_current_room(s(&id));
            u.set_current_room_name(s(name));
            u.set_current_room_topic(s(first_line(&topic)));
            u.set_current_room_topic_full(s(&topic));
            u.set_thread_open(false);
            u.set_loading_history(false);
            u.set_has_older(false);
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_can_moderate(false);
            u.set_can_delete_others(false);
            u.set_stick_bottom(true);
        });
        self.show_messages().await;
    }

    /// Forgets the room being previewed (and its messages), if any.
    fn end_preview(&self) -> Option<(whisker_core::rooms::Preview, PreviewFrom)> {
        let ended = {
            let mut st = self.st.lock().unwrap();
            let ended = st.preview.take();
            if let (Some((p, _)), Some(account)) = (&ended, st.account) {
                let key = (account, p.room_id.clone());
                st.messages.remove(&key);
                st.reactions.remove(&key);
                if st.room.as_ref() == Some(&p.room_id) {
                    st.room = None;
                }
            }
            ended
        };
        if ended.is_some() {
            self.ui(|u| u.set_current_preview(false));
        }
        ended
    }

    /// "Join" on a preview.
    async fn preview_join(&self) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some((p, _)) = self.st.lock().unwrap().preview.clone() else { return };
        self.ui(|u| u.set_preview_busy(true));
        let target: &matrix_sdk::ruma::RoomOrAliasId = (&*p.room_id).into();
        match timeline::join_patiently(&client, target, &p.via).await {
            Ok(room) => {
                timeline::check_room_type(&room).await;
                self.end_preview();
                self.ui(|u| u.set_stick_bottom(true));
                self.select_room(p.room_id.to_string()).await;
            }
            Err(e) => {
                let m = format!("Couldn't join: {e:#}");
                self.ui(move |u| {
                    u.set_preview_busy(false);
                    u.set_preview_note(s(m));
                });
            }
        }
    }

    /// Leaves a preview without joining, back to where it was opened.
    async fn preview_close(&self) {
        let Some((_, from)) = self.end_preview() else { return };
        match from {
            PreviewFrom::Explore => {
                self.ui(|u| {
                    u.set_current_room(s(""));
                    u.set_exploring(true);
                });
                self.show_messages().await;
                self.refresh_rooms().await;
            }
            PreviewFrom::Room(Some(id)) => self.select_room(id.to_string()).await,
            PreviewFrom::Room(None) => {
                self.ui(|u| u.set_current_room(s("")));
                self.show_messages().await;
                self.refresh_rooms().await;
            }
        }
    }

    /// "Preview" on a room listed on the open space's page.
    async fn space_preview(&self, id: String) {
        let Some((key, _)) = self.current_room().await else { return };
        let via = self.st.lock().unwrap().space_rooms.get(&key).and_then(|(_, l)| l.iter().find(|r| r.room_id.as_str() == id).map(|r| r.via.iter().map(|v| v.to_string()).collect()));
        self.open_preview(id, via.unwrap_or_default()).await;
    }

    /// "Preview" on a room in Explore: its directory's server knows it.
    async fn explore_preview(&self, id: String) {
        let server = self.st.lock().unwrap().explore.0.clone();
        let via = whisker_core::rooms::normalize_server(&server).into_iter().collect();
        self.open_preview(id, via).await;
    }

    async fn profile_edit(&self, action: String, id: String, value: String) {
        // The account's writing style (kept in its vault, not on the server).
        if action == "writing" {
            let (what, v) = value.split_once('\n').unwrap_or((&value, ""));
            return self.set_account_writing(id, what.to_owned(), v.to_owned()).await;
        }
        let Ok(aid) = id.parse::<AccountId>() else { return };
        let Some(client) = self.mgr.client(aid).await else { return };
        let r = match action.as_str() {
            "make-ai" | "make-human" => {
                let ai = action == "make-ai";
                if !ai && let Some(h) = self.st.lock().unwrap().agents.remove(&aid) {
                    h.abort();
                }
                match self.mgr.set_kind(aid, if ai { AccountKind::Agent } else { AccountKind::Human }).await {
                    Ok(()) if ai => {
                        self.mgr.vouch_own().await;
                        self.open_settings(format!("ai:{aid}")).await;
                        self.settings_msg("Now pick the AI's API and model, then turn it on.");
                    }
                    Ok(()) => {
                        self.open_settings(format!("account:{aid}")).await;
                        self.settings_msg("This account is a normal account again.");
                    }
                    Err(e) => self.settings_msg(format!("{e:#}")),
                }
                return;
            }
            "move-vault" => {
                let Some((to, name)) = value.parse::<usize>().ok().and_then(|i| self.vault_list_now(i)) else { return };
                match self.mgr.move_to_vault(aid, &to).await {
                    Ok(()) => {
                        self.note_account_vaults().await;
                        self.sticker_vault_changed(false);
                        self.refresh_accounts().await;
                        self.open_settings(format!("account:{aid}")).await;
                        self.settings_msg(if name == "Main vault" { "Moved to your main vault.".to_owned() } else { format!("Moved to {name}. It now only shows while that vault is unlocked.") });
                    }
                    Err(e) => {
                        self.open_settings(format!("account:{aid}")).await;
                        self.settings_msg(format!("Couldn't move it: {e:#}"));
                    }
                }
                return;
            }
            "rename-device" | "remove-device" => {
                let Some((device, v)) = value.split_once('\n') else { return };
                let rename = action == "rename-device";
                self.ui(move |u| u.set_devices_status(s(if rename { "Renaming…" } else { "Removing…" })));
                let r = if rename { whisker_core::devices::rename(&client, device, v).await } else { whisker_core::devices::remove(&client, device, v).await };
                self.load_devices(aid);
                match r {
                    Ok(()) => self.settings_msg(if rename { "Session renamed." } else { "Session signed out." }),
                    Err(e) if rename => self.settings_msg(format!("Couldn't rename the session: {e:#}")),
                    Err(e) => self.settings_msg(format!("Couldn't remove the session (is the password right?): {e:#}")),
                }
                return;
            }
            "name" => whisker_core::rooms::set_display_name(&client, &value).await,
            "remove-avatar" => whisker_core::rooms::set_avatar(&client, None).await,
            "export-keys" => {
                if value.chars().count() < 8 {
                    return self.settings_msg("Use a passphrase of at least 8 characters; you'll need it to import the file.");
                }
                let Some(path) = save_file_as("Export room keys", "whisker-keys.txt".into()).await else {
                    #[cfg(target_os = "android")]
                    self.settings_msg("Couldn't export keys: Whisker's own folder can't be written to.");
                    return;
                };
                self.settings_msg("Exporting keys…");
                let r = match client.encryption().export_room_keys(path.clone(), &value, |_| true).await {
                    Ok(()) => {
                        whisker_core::vault::owner_only(&path, false);
                        finish_save(&path, "text/plain").await
                    }
                    Err(e) => Err(format!("{e:#}")),
                };
                self.settings_msg(match r {
                    Ok(shown) => format!("Keys exported to {shown}. Keep the file and its passphrase safe: together they unlock your messages."),
                    Err(e) => format!("Couldn't export keys: {e}"),
                });
                return;
            }
            "import-keys" => {
                if value.is_empty() {
                    return self.settings_msg("Enter the passphrase the key file was exported with.");
                }
                let Some(path) = pick_path("Import room keys").await else {
                    return;
                };
                self.settings_msg("Importing keys…");
                // Picked from another app (only in memory): the import reads a
                // file, so it gets a copy in a private scratch folder (in
                // memory on Linux) for that long, wiped after.
                let scratch = whisker_core::stores::scratch();
                let path = match (whisker_core::memfiles::get(&path), &scratch) {
                    (Some(d), Some(sc)) => match sc.write("keys.txt", &d) {
                        Ok(p) => p,
                        Err(e) => return self.settings_msg(format!("Couldn't read the key file: {e}")),
                    },
                    (Some(_), None) => return self.settings_msg("Couldn't read the key file: no private folder for it"),
                    (None, _) => path,
                };
                let r = client.encryption().import_room_keys(path, &value).await;
                drop(scratch);
                self.settings_msg(match r {
                    Ok(r) => format!("Imported {} of {} keys. Older encrypted messages will show when you reopen a room.", r.imported_count, r.total_count),
                    Err(e) => format!("Couldn't import keys (is the passphrase right?): {e}"),
                });
                let mut st = self.st.lock().unwrap();
                st.messages.retain(|(a, _), _| *a != aid);
                st.older.retain(|(a, _), _| *a != aid);
                return;
            }
            "secure" | "reset-identity" => {
                use whisker_core::verify;
                self.settings_msg("Setting up verification…");
                let r = if action == "secure" {
                    verify::ensure_identity(&client, Some(&value)).await.and_then(|ok| if ok { Ok(()) } else { Err(anyhow::anyhow!("the server wants your password")) })
                } else {
                    verify::reset_identity(&client, &value).await
                };
                if let Err(e) = r {
                    return self.settings_msg(format!("Couldn't set up verification (is the password right?): {e:#}"));
                }
                self.mgr.vouch_own().await;
                // A recovery key straight away, so the next login can verify itself.
                let key = verify::enable_recovery(&client).await;
                self.open_settings(format!("account:{aid}")).await;
                match key {
                    Ok(k) => {
                        self.show_recovery_key(k);
                        self.settings_msg("This session is verified.");
                    }
                    Err(e) => self.settings_msg(format!("This session is verified, but the recovery key couldn't be made: {e:#}")),
                }
                return;
            }
            "make-recovery" => {
                self.settings_msg("Making a recovery key and backing up your keys…");
                let key = whisker_core::verify::enable_recovery(&client).await;
                self.open_settings(format!("account:{aid}")).await;
                match key {
                    Ok(k) => self.show_recovery_key(k),
                    Err(e) => self.settings_msg(format!("Couldn't make a recovery key: {e:#}")),
                }
                return;
            }
            "new-recovery" => {
                self.settings_msg("Making a new recovery key…");
                let key = whisker_core::verify::new_recovery_key(&client).await;
                self.open_settings(format!("account:{aid}")).await;
                match key {
                    Ok(k) => self.show_recovery_key(Some(k)),
                    Err(e) => self.settings_msg(format!("Couldn't make a new recovery key: {e:#}")),
                }
                return;
            }
            "verify-self" => {
                let Some(me) = client.user_id().map(ToOwned::to_owned) else { return };
                self.ui(|u| {
                    u.set_verify_self(true);
                    u.set_verify_state(s("waiting"));
                    u.set_verify_message(s(""));
                    u.set_verify_open(true);
                });
                if let Err(e) = whisker_core::verify::start(&client, &self.mgr.event_sender(), aid, &me).await {
                    let m = format!("{e:#}");
                    self.ui(move |u| {
                        u.set_verify_state(s("cancelled"));
                        u.set_verify_message(s(m));
                    });
                }
                return;
            }
            "avatar" => {
                let Some(path) = pick_paths("Choose a profile picture", IMAGE_EXTS, false).await.into_iter().next() else { return };
                self.settings_msg("Uploading picture…");
                whisker_core::rooms::set_avatar(&client, Some(&path)).await
            }
            _ => return,
        };
        match r {
            Ok(()) => {
                self.mgr.refresh_profile(aid).await;
                self.open_settings(format!("account:{aid}")).await;
                self.settings_msg("Profile updated.");
            }
            Err(e) => self.settings_msg(format!("Couldn't update your profile: {e:#}")),
        }
    }

    /// Lists `aid`'s sessions on its account page (asks the server, so it
    /// fills in after the page opens).
    fn load_devices(&self, aid: AccountId) {
        self.ui(|u| {
            u.set_devices(ModelRc::default());
            u.set_devices_status(s("Loading sessions…"));
        });
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(aid).await else { return };
            let r = whisker_core::devices::list(&client).await;
            c.ui(move |u| {
                // The page moved on to another account meanwhile.
                if u.get_account_form().id != aid.to_string().as_str() {
                    return;
                }
                match r {
                    Ok(list) => {
                        let rows: Vec<DeviceRow> = list
                            .iter()
                            .map(|d| DeviceRow {
                                id: s(&d.id),
                                name: s(&d.name),
                                seen: s(d.last_seen.and_then(|ms| UInt::new(ms)).map(|ms| seen_label(MilliSecondsSinceUnixEpoch(ms))).unwrap_or_default()),
                                current: d.current,
                            })
                            .collect();
                        u.set_devices(ModelRc::new(VecModel::from(rows)));
                        u.set_devices_status(s(""));
                    }
                    Err(e) => u.set_devices_status(s(format!("Couldn't load the sessions: {e:#}"))),
                }
            });
        });
    }

    /// Shows a just-made recovery key on the account page.
    fn show_recovery_key(&self, key: Option<String>) {
        let Some(key) = key else { return };
        self.ui(move |u| {
            let mut f = u.get_account_form();
            f.recovery_key = s(&key);
            f.recovery_on = true;
            u.set_account_form(f);
        });
    }

    async fn verify_action(&self, action: String) {
        let current = self.st.lock().unwrap().verifying.clone();
        if action == "close" {
            self.st.lock().unwrap().verifying = None;
            self.ui(|u| u.set_verify_open(false));
            // The verified badge may have changed.
            if let Some((_, user, _)) = current
                && let Some(key) = self.current()
            {
                self.open_profile(&key, user).await;
            }
            return;
        }
        let Some((account, user, flow)) = current else {
            return self.ui(|u| u.set_verify_open(false));
        };
        let Some(client) = self.mgr.client(account).await else { return };
        let tx = self.mgr.event_sender();
        let r = match action.as_str() {
            "accept" => whisker_core::verify::accept(&client, &tx, account, &user, &flow).await,
            "match" => whisker_core::verify::confirm(&client, &user, &flow, true).await,
            "mismatch" => whisker_core::verify::confirm(&client, &user, &flow, false).await,
            "cancel" => {
                let r = whisker_core::verify::cancel(&client, &user, &flow).await;
                self.st.lock().unwrap().verifying = None;
                self.ui(|u| u.set_verify_open(false));
                r
            }
            _ => Ok(()),
        };
        if let Err(e) = r {
            let m = format!("{e:#}");
            self.ui(move |u| {
                u.set_verify_state(s("cancelled"));
                u.set_verify_message(s(m));
            });
        }
    }

    async fn on_verification(&self, account: AccountId, user: OwnedUserId, flow: String, state: whisker_core::verify::VerifyState) {
        use whisker_core::verify::VerifyState as V;
        {
            let mut st = self.st.lock().unwrap();
            // One verification at a time; others time out on their own.
            if st.verifying.as_ref().is_some_and(|(a, u, f)| (*a, u, f) != (account, &user, &flow)) {
                return;
            }
            st.verifying = Some((account, user.clone(), flow.clone()));
        }
        let name = match self.mgr.client(account).await {
            Some(c) => match c.account().fetch_user_profile_of(&user).await {
                Ok(p) => p.get_static::<matrix_sdk::ruma::profile::DisplayName>().ok().flatten().unwrap_or_else(|| user.localpart().to_owned()),
                Err(_) => user.localpart().to_owned(),
            },
            None => user.localpart().to_owned(),
        };
        let is_self = self.mgr.client(account).await.and_then(|c| c.user_id().map(|u| u == user)).unwrap_or(false);
        let (tag, emojis, msg) = match state {
            V::Incoming { .. } => ("incoming", vec![], String::new()),
            V::Waiting => ("waiting", vec![], String::new()),
            V::Emojis(e) => ("emojis", e, String::new()),
            V::Confirmed => ("confirmed", vec![], String::new()),
            V::Done => ("done", vec![], String::new()),
            V::Cancelled(m) => ("cancelled", vec![], m),
        };
        if tag == "done" {
            // Look them up again: they're verified now.
            self.st.lock().unwrap().trust.retain(|(a, u), _| (*a, u) != (account, &user));
            if is_self {
                let me = self.clone();
                self.spawn(async move { me.watch_own_verified(account).await });
            }
        }
        if matches!(tag, "done" | "cancelled") {
            // Keep the screen, but stop tracking so new requests can come in.
            self.st.lock().unwrap().verifying = None;
        }
        self.ui(move |u| {
            let items: Vec<EmojiItem> = emojis.iter().map(|(sym, n)| EmojiItem { symbol: s(sym), name: s(n) }).collect();
            u.set_verify_emojis(ModelRc::new(VecModel::from(items)));
            u.set_verify_name(s(&name));
            u.set_verify_self(is_self);
            u.set_verify_state(s(tag));
            u.set_verify_message(s(msg));
            u.set_verify_open(true);
        });
    }

    /// After verifying this login with another: the other session's
    /// signature on it comes a moment later (through a keys query), so the
    /// account page's "This session isn't verified yet" is checked again
    /// for a while and turned to verified as soon as it is, without having
    /// to leave the page and come back.
    async fn watch_own_verified(&self, account: AccountId) {
        let Some(client) = self.mgr.client(account).await else { return };
        for _ in 0..30 {
            let verified = whisker_core::verify::own_session(&client).await == 2;
            if verified {
                // Others may have passed this device over while it wasn't
                // verified: its post-quantum key is said again for them.
                let c = client.clone();
                self.spawn(async move { whisker_core::secure::announce_again(&c).await });
                let id = account.to_string();
                self.ui(move |u| {
                    if u.get_current_account().as_str() == id {
                        u.set_current_device_unverified(false);
                    }
                    let mut f = u.get_account_form();
                    if f.id.as_str() == id && f.session_verified != 2 {
                        f.session_verified = 2;
                        u.set_account_form(f);
                    }
                });
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    /// Goes to a pinned message (from the list in Room info).
    async fn go_to_pinned(&self, id: String) {
        let Ok(target) = OwnedEventId::try_from(id) else { return };
        let Some((key, room)) = self.current_room().await else { return };
        self.jump_to(&key, &room, target).await;
    }

    async fn profile_requested(&self, user: String) {
        let Ok(user) = OwnedUserId::try_from(user) else { return };
        let Some(key) = self.current() else { return };
        self.open_profile(&key, user).await;
    }

    /// Shows the room info panel: description, pinned messages, settings, members.
    async fn open_room_info(&self) {
        let Some((key, room)) = self.current_room().await else { return };
        let d = whisker_core::rooms::details(&room).await;
        // A space: your rooms, those it lists first, to add or take out.
        let mut space_rooms: Vec<(String, String, bool)> = Vec::new();
        if timeline::is_space(&room) {
            let inside: std::collections::HashSet<OwnedRoomId> = timeline::read_space_children(&room).await.into_iter().collect();
            for r in room.client().joined_rooms() {
                if r.room_id() == room.room_id() || timeline::is_space(&r) {
                    continue;
                }
                space_rooms.push((r.room_id().to_string(), timeline::room_name(&r).await, inside.contains(r.room_id())));
            }
            space_rooms.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        }
        self.ui(move |u| {
            let items: Vec<SpacePickItem> = space_rooms.iter().map(|(id, name, inside)| SpacePickItem { id: s(id), name: s(name), inside: *inside }).collect();
            u.set_space_picks(ModelRc::new(VecModel::from(items)));
        });
        self.fetch_avatars(key.0, d.avatar.clone());
        let px = self.avatars.clone();
        let (id, pinned) = (key.1.to_string(), d.pinned.clone());
        // Who this device leaves out of the padlock's secrets here, and why
        // (it may ask servers, so it comes after the rest).
        self.ui(|u| {
            u.set_pq_left_out(s(""));
            u.set_pq_identity_changes(ModelRc::new(VecModel::from(Vec::<IdentityChange>::new())));
        });
        if d.pq || whisker_core::secure::lock_on(&room) {
            let me = self.clone();
            let r = room.clone();
            self.spawn(async move {
                // Changed identities first: they come from what's kept here.
                if let Ok(list) = whisker_core::secure::identity_changes(&r).await {
                    let rows: Vec<IdentityChange> = list
                        .into_iter()
                        .map(|(user, was, now, identity)| IdentityChange { user: s(user), was: s(was), now: s(now), identity: s(identity) })
                        .collect();
                    me.ui(move |u| u.set_pq_identity_changes(ModelRc::new(VecModel::from(rows))));
                }
                let text = match whisker_core::secure::left_out(&r).await {
                    Ok(list) => list.iter().map(|(user, device, why)| format!("• {user}, {device}: {why}")).collect::<Vec<_>>().join("\n"),
                    Err(e) => format!("Couldn't check who can read them: {e:#}"),
                };
                me.ui(move |u| u.set_pq_left_out(s(text)));
            });
        }
        self.ui(move |u| {
            let (initial, hue) = initial_hue(&d.name);
            let avatar = ui::with(|m| m.avatar(&d.avatar, &px)).unwrap_or_default();
            u.set_room_details(RoomDetails {
                id: s(&id),
                name: s(&d.name),
                topic: s(&d.topic),
                alias: s(&d.alias),
                initial,
                hue,
                avatar,
                encrypted: d.encrypted,
                join_rule: s(&d.join_rule),
                join_kind: s(&d.join_kind),
                can_set_join: d.can_set_join,
                history: s(&d.history),
                secure: s(&d.secure),
                members: s(format!("{} members", d.members)),
                can_edit: d.can_edit,
                can_set_avatar: d.can_set_avatar,
                can_invite: d.can_invite,
                can_move_pq: d.can_move_pq,
                pq: d.pq,
            });
            u.set_current_pins(pinned.len() as i32);
            let pins: Vec<PinnedItem> = pinned.iter().map(|(w, t, id)| PinnedItem { who: s(w), text: s(t), id: s(id) }).collect();
            u.set_pinned(ModelRc::new(VecModel::from(pins)));
            u.set_members(ModelRc::default());
            u.set_media_sections(ModelRc::default());
            u.set_file_sections(ModelRc::default());
            u.set_link_sections(ModelRc::default());
            u.set_files_shown(false);
            u.set_files_loading(false);
            u.set_members_loading(true);
            u.set_room_info_status(s(""));
            u.set_info_editing(false);
            u.set_profile_open(false);
            u.set_room_info_open(true);
            u.set_pane(2);
        });
        // What this device knows first (instant), then the full list.
        if let Ok(list) = whisker_core::rooms::members_cached(&room).await
            && !list.is_empty()
        {
            self.show_members(key.0, list, true);
        }
        match whisker_core::rooms::members(&room).await {
            Ok(list) => self.show_members(key.0, list, false),
            Err(e) => {
                let m = format!("Couldn't load members: {e}");
                self.ui(move |u| {
                    u.set_members_loading(false);
                    u.set_room_info_status(s(m));
                });
            }
        }
    }

    /// Fills the room info's member list (`loading`: more may come).
    fn show_members(&self, account: AccountId, list: Vec<whisker_core::rooms::Member>, loading: bool) {
        self.fetch_avatars(account, list.iter().take(200).filter_map(|m| m.avatar.clone()));
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<MemberItem> = ui::with(|m| {
                list.iter()
                    .map(|mem| {
                        let (initial, hue) = initial_hue(&mem.name);
                        MemberItem {
                            user_id: s(mem.user_id.as_str()),
                            name: s(&mem.name),
                            initial,
                            hue,
                            avatar: m.avatar(&mem.avatar, &px),
                            role: s(whisker_core::rooms::role_name(mem.level)),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_members(ModelRc::new(VecModel::from(items)));
            u.set_members_loading(loading);
        });
    }

    async fn room_invite(&self, users: String) {
        let Some((_, room)) = self.current_room().await else { return };
        // Said at once: one to another server waits for that server, and
        // nothing showed meanwhile, as if the button did nothing.
        let asked = users.split([',', ' ', '\n']).filter(|u| !u.trim().is_empty()).count();
        self.ui(move |u| u.set_room_info_status(s(if asked == 1 { "Inviting…".to_owned() } else { format!("Inviting {asked} people…") })));
        let m = match whisker_core::rooms::invite(&room, &users).await {
            Ok(results) => {
                let done: Vec<String> = results.iter().filter(|(_, r)| r.is_ok()).map(|(u, _)| u.to_string()).collect();
                let failed: Vec<String> = results.iter().filter_map(|(u, r)| r.as_ref().err().map(|e| format!("couldn't invite {u}: {e:#}"))).collect();
                let mut lines = Vec::new();
                if !done.is_empty() {
                    lines.push(format!("Invited {}.", done.join(", ")));
                }
                lines.extend(failed);
                lines.join("\n")
            }
            Err(e) => format!("{e:#}"),
        };
        self.ui(move |u| u.set_room_info_status(s(m)));
    }

    /// "change" picks a picture for the open room's icon; "remove" clears it.
    async fn room_avatar(&self, action: String) {
        let Some((_, room)) = self.current_room().await else { return };
        let r = match action.as_str() {
            "remove" => whisker_core::rooms::set_room_avatar(&room, None).await,
            "change" => {
                let Some(path) = pick_paths("Choose a room picture", IMAGE_EXTS, false).await.into_iter().next() else { return };
                self.ui(|u| u.set_room_info_status(s("Uploading picture…")));
                whisker_core::rooms::set_room_avatar(&room, Some(&path)).await
            }
            _ => return,
        };
        match r {
            Ok(()) => {
                self.open_room_info().await;
                self.ui(|u| u.set_room_info_status(s("Picture updated.")));
                self.schedule_rooms();
            }
            Err(e) => {
                let m = format!("Couldn't change the picture: {e:#}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    async fn set_join_rule(&self, rule: String) {
        let Some((key, room)) = self.current_room().await else { return };
        let Some(client) = self.mgr.client(key.0).await else { return };
        match whisker_core::rooms::set_join_rule(&client, &room, &rule).await {
            Ok(()) => {
                self.ui(|u| u.set_room_info_status(s("Saved.")));
                // The server's answer comes with the next sync.
                tokio::time::sleep(Duration::from_millis(800)).await;
                self.open_room_info().await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    async fn room_edit(&self, name: String, topic: String) {
        let Some((_, room)) = self.current_room().await else { return };
        match whisker_core::rooms::edit(&room, &name, &topic).await {
            Ok(()) => {
                self.ui(|u| u.set_room_info_status(s("Saved.")));
                self.open_room_info().await;
                self.schedule_rooms();
            }
            Err(e) => {
                let m = format!("Couldn't save: {e}");
                self.ui(move |u| u.set_room_info_status(s(m)));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_room(&self, name: String, topic: String, public: bool, alias: String, encrypted: bool, invite: String, hidden: bool, pq: bool, space: bool) {
        // A space is never encrypted (the options are hidden for one).
        let encrypted = encrypted && !space;
        // Only for a private, encrypted room (the options are hidden otherwise).
        let secure = if encrypted && !public { whisker_core::secure::Kind { pq, hidden_state: hidden } } else { Default::default() };
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let invite = match whisker_core::rooms::parse_users(&invite) {
            Ok(i) => i,
            Err(e) => {
                let m = format!("{e:#}");
                return self.ui(move |u| u.set_create_error(s(m)));
            }
        };
        self.ui(|u| {
            u.set_busy(true);
            u.set_create_error(s(""));
        });
        let res = whisker_core::rooms::create_room(&client, whisker_core::rooms::NewRoom { name, topic, public, alias, encrypted, invite, secure, direct: false, space }).await;
        self.ui(|u| u.set_busy(false));
        match res {
            Ok(room) => {
                // Some servers encrypt every new room whatever was asked:
                // said, so nobody thinks it's readable without keys.
                if !encrypted && room.latest_encryption_state().await.is_ok_and(|s| s.is_encrypted()) {
                    self.status("Your server encrypted this room anyway (it's set to encrypt every new room). Encryption can't be turned off once it's on.");
                }
                self.ui(|u| {
                    u.set_create_open(false);
                    u.set_exploring(false);
                    u.set_pane(2);
                    u.set_stick_bottom(true);
                });
                self.select_room(room.room_id().to_string()).await;
            }
            Err(e) => {
                let m = format!("{e:#}");
                self.ui(move |u| u.set_create_error(s(m)));
            }
        }
    }

    /// "Direct message" in Create a room: a chat with someone known only by
    /// their address. An ordinary one already open with them is opened
    /// instead; one with the post-quantum lock is always new.
    async fn start_dm(&self, user: String, encrypted: bool, pq: bool) {
        let Some(account) = self.st.lock().unwrap().account else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        let fail = |c: &Self, m: String| c.ui(move |u| u.set_create_error(s(m)));
        let user = user.trim().to_owned();
        let user = if user.starts_with('@') || user.is_empty() { user } else { format!("@{user}") };
        let Ok(user) = OwnedUserId::try_from(user.as_str()) else {
            return fail(self, format!("“{user}” isn't an address like @name:server"));
        };
        if client.user_id() == Some(user.as_ref()) {
            return fail(self, "That's your own address.".to_owned());
        }
        let pq = pq && encrypted;
        let existing = if pq { None } else { client.get_dm_room(&user).filter(|r| r.state() != matrix_sdk::RoomState::Left) };
        // Only a chat encrypted the way that was asked for: an encrypted DM
        // must never quietly open an old unencrypted chat.
        let existing = match existing {
            Some(r) if r.latest_encryption_state().await.map(|e| e.is_encrypted()).unwrap_or(false) == encrypted => Some(r),
            _ => None,
        };
        let room = match existing {
            Some(r) => Ok(r),
            None => {
                self.ui(|u| {
                    u.set_busy(true);
                    u.set_create_error(s(""));
                });
                // Somebody who doesn't exist can't be invited: said before a room is made.
                if let Err(e) = client.account().fetch_user_profile_of(&user).await {
                    if e.as_client_api_error().is_some_and(|c| c.status_code.as_u16() == 404) {
                        self.ui(|u| u.set_busy(false));
                        return fail(self, format!("{user} doesn't seem to exist. Check the address."));
                    }
                }
                let secure = whisker_core::secure::Kind { pq, hidden_state: false };
                let new = whisker_core::rooms::NewRoom {
                    name: String::new(),
                    topic: String::new(),
                    public: false,
                    alias: String::new(),
                    encrypted,
                    invite: vec![user.clone()],
                    secure,
                    direct: true,
                    space: false,
                };
                let r = whisker_core::rooms::create_room(&client, new).await;
                self.ui(|u| u.set_busy(false));
                r
            }
        };
        match room {
            Ok(room) => {
                self.ui(|u| {
                    u.set_create_open(false);
                    u.set_exploring(false);
                    u.set_pane(2);
                    u.set_stick_bottom(true);
                });
                self.select_room(room.room_id().to_string()).await;
            }
            Err(e) => fail(self, format!("{e:#}")),
        }
    }

    /// The room panel's file list: "load" starts it (with the files already
    /// loaded in the chat), "more" looks further back through the room's
    /// history, "older-T" and "newer-T" turn tab T's page (an older page that
    /// isn't loaded yet is looked for first).
    async fn room_files(&self, what: String) {
        let Some((key, room)) = self.current_room().await else { return };
        // The filter above the list: back to each tab's first page.
        if let Some(q) = what.strip_prefix("filter:") {
            let filter = {
                let mut st = self.st.lock().unwrap();
                let Some(f) = st.files.as_mut().filter(|f| f.key == key) else { return };
                f.words = find::words(q);
                f.page = [0; FILE_TABS];
                f.filter_gen += 1;
                if f.words.is_empty() {
                    None
                } else {
                    Some(f.filter_gen)
                }
            };
            self.show_files(false);
            // The filter covers the whole room, not only the files found
            // so far: it looks further back until the start (or
            // FILES_FILTER_PAGES pages), stopping when the filter changes.
            let Some(filter) = filter else { return };
            let mut asked = 0;
            loop {
                let go_on = {
                    let st = self.st.lock().unwrap();
                    st.files.as_ref().filter(|f| f.key == key).is_some_and(|f| f.filter_gen == filter && (!f.asked || f.token.is_some()))
                };
                if !go_on || asked >= FILES_FILTER_PAGES || self.current().as_ref() != Some(&key) {
                    break;
                }
                self.look_for_files(&key, &room, None, FILES_PAGES_PER_LOOK).await;
                asked += FILES_PAGES_PER_LOOK;
                if self.st.lock().unwrap().files_failed.is_some() {
                    break;
                }
                let same = self.st.lock().unwrap().files.as_ref().is_some_and(|f| f.filter_gen == filter);
                if same {
                    self.show_files_after_look();
                }
            }
            return;
        }
        if let Some((dir, tab)) = what.split_once('-').and_then(|(d, t)| Some((d.to_owned(), t.parse::<usize>().ok().filter(|t| *t < FILE_TABS)?))) {
            let need_more = {
                let mut st = self.st.lock().unwrap();
                let Some(f) = st.files.as_mut().filter(|f| f.key == key) else { return };
                let count = f.items.iter().filter(|m| f.lists(m, tab)).count();
                match dir.as_str() {
                    "newer" => {
                        f.page[tab] = f.page[tab].saturating_sub(1);
                        false
                    }
                    "older" if (f.page[tab] + 1) * FILES_PAGE[tab] < count => {
                        f.page[tab] += 1;
                        false
                    }
                    "older" => !f.asked || f.token.is_some(),
                    _ => return,
                }
            };
            if !need_more {
                return self.show_files(false);
            }
            // The next page isn't loaded: look further back for this tab's
            // kind of file (a look that only turned up the other kind left
            // it on the same page), then go to it if anything turned up.
            let want = {
                let st = self.st.lock().unwrap();
                let Some(f) = st.files.as_ref().filter(|f| f.key == key) else { return };
                (tab, (f.page[tab] + 2) * FILES_PAGE[tab])
            };
            self.look_for_files(&key, &room, Some(want), FILES_PAGES_PER_TURN).await;
            let (turned, more) = {
                let mut st = self.st.lock().unwrap();
                let Some(f) = st.files.as_mut().filter(|f| f.key == key) else { return };
                let count = f.items.iter().filter(|m| f.lists(m, tab)).count();
                let turned = (f.page[tab] + 1) * FILES_PAGE[tab] < count;
                if turned {
                    f.page[tab] += 1;
                }
                (turned, !f.asked || f.token.is_some())
            };
            let failed = self.st.lock().unwrap().files_failed.is_some();
            self.show_files_after_look();
            if !turned && more && !failed {
                let note = match tab {
                    0 => "No older pictures or videos turned up in that stretch of the room's history: Older looks further back.",
                    1 => "No older files turned up in that stretch of the room's history: Older looks further back.",
                    _ => "No older links turned up in that stretch of the room's history: Older looks further back.",
                };
                self.ui(move |u| u.set_files_note(s(note)));
            }
            return;
        }
        {
            let mut st = self.st.lock().unwrap();
            let fresh = what == "load" || st.files.as_ref().is_none_or(|f| f.key != key);
            if fresh {
                let items: Vec<HistoryItem> = st.messages.get(&key).map(|l| l.iter().filter(|m| is_listed_file(m)).cloned().collect()).unwrap_or_default();
                st.files = Some(RoomFiles { key: key.clone(), words: Vec::new(), filter_gen: 0, items, thumbs: HashMap::new(), token: None, asked: false, page: [0; FILE_TABS], on_page: HashSet::new(), walked: Vec::new() });
            }
        }
        // Enough for a first page of Media, the tab that opens first.
        self.look_for_files(&key, &room, Some((0, FILES_PAGE[0])), FILES_PAGES_PER_LOOK).await;
        self.show_files_after_look();
    }

    /// One look further back through the room's history for files (at most
    /// [`FILES_PAGES_PER_LOOK`] requests): until `want` (a tab, and how many
    /// of its kind of file) is met, or [`FILES_PER_LOOK`] new ones of any
    /// kind without it.
    async fn look_for_files(&self, key: &RoomKey, room: &matrix_sdk::Room, want: Option<(usize, usize)>, most: usize) {
        let (mut token, mut asked) = {
            let st = self.st.lock().unwrap();
            let Some(f) = st.files.as_ref().filter(|f| &f.key == key) else { return };
            (f.token.clone(), f.asked)
        };
        self.show_files(true);
        let mut found = 0;
        for _ in 0..most {
            if asked && token.is_none() {
                break;
            }
            match timeline::history_within(room, token.clone(), PAGE, 1).await {
                Ok(page) => {
                    let next = page.older.clone().filter(|t| Some(t) != token.as_ref());
                    let mut st = self.st.lock().unwrap();
                    let Some(f) = st.files.as_mut().filter(|f| &f.key == key) else { return };
                    if f.walked.len() < WALKED_PAGES {
                        f.walked.push(timeline::Page { older: next.clone(), ..page.clone() });
                    }
                    for m in page.items.into_iter().filter(is_listed_file) {
                        if !f.items.iter().any(|x| x.event_id == m.event_id) {
                            f.items.push(m);
                            found += 1;
                        }
                    }
                    (f.token, f.asked) = (next.clone(), true);
                    (token, asked) = (next, true);
                }
                Err(e) => {
                    tracing::info!("couldn't look for files in {}: {e:#}", key.1);
                    self.st.lock().unwrap().files_failed = Some(e.to_string());
                    break;
                }
            }
            let met = match want {
                Some((tab, n)) => self.st.lock().unwrap().files.as_ref().is_some_and(|f| f.items.iter().filter(|m| f.lists(m, tab)).count() >= n),
                None => found >= FILES_PER_LOOK,
            };
            if met || self.current().as_ref() != Some(key) {
                break;
            }
        }
    }

    fn show_files_after_look(&self) {
        let failed = self.st.lock().unwrap().files_failed.take();
        if let Some(e) = failed {
            let note = format!("Couldn't look further back right now ({e}). A server in this room may be down; try again later.");
            self.ui(move |u| u.set_files_note(s(note)));
            self.show_files_list(false);
        } else {
            self.show_files(false);
        }
    }

    fn show_files(&self, loading: bool) {
        let (more, empty, filtered, none_match) = {
            let st = self.st.lock().unwrap();
            let Some(f) = st.files.as_ref() else { return };
            let none_match = !f.words.is_empty() && !f.items.iter().any(|m| file_listed(m) && find::hit(&f.words, m));
            (!f.asked || f.token.is_some(), f.items.is_empty(), !f.words.is_empty(), none_match)
        };
        let note = match (empty, more) {
            _ if none_match && more => "Nothing matches in the files found so far. Older › looks further back.",
            _ if none_match => "Nothing matches.",
            (true, false) => "No files have been sent in this room.",
            (true, true) => "No files found yet.",
            (false, false) if !filtered => "That's every file in the room.",
            _ => "",
        };
        self.ui(move |u| u.set_files_note(s(note)));
        self.show_files_list(loading);
    }

    /// Shows the page each tab is on. Only those pages' previews are kept:
    /// turning the page lets go of the last one's (fetched again on the way
    /// back), so a long list never piles up in memory.
    fn show_files_list(&self, loading: bool) {
        #[allow(clippy::type_complexity)]
        let (rows, pages) = {
            let mut guard = self.st.lock().unwrap();
            let st = &mut *guard;
            let cards = &st.link_cards;
            let Some(f) = st.files.as_mut() else { return };
            let more = !f.asked || f.token.is_some();
            let mut items: Vec<&HistoryItem> = f.items.iter().filter(|m| file_listed(m) && find::hit(&f.words, m)).collect();
            items.sort_by_key(|m| std::cmp::Reverse(m.ts));
            let mut shown: Vec<&HistoryItem> = Vec::new();
            let mut pages = [(0usize, false, false); FILE_TABS];
            for tab in 0..FILE_TABS {
                let all: Vec<&HistoryItem> = items.iter().copied().filter(|m| file_tab(m) == tab).collect();
                let size = FILES_PAGE[tab];
                let last = all.len().saturating_sub(1) / size;
                let page = f.page[tab].min(last);
                f.page[tab] = page;
                let loaded_older = (page + 1) * size < all.len();
                pages[tab] = (page, loaded_older, loaded_older || more);
                shown.extend(all.into_iter().skip(page * size).take(size));
            }
            let on_page: HashSet<OwnedEventId> = shown.iter().map(|m| m.event_id.clone()).collect();
            #[allow(clippy::type_complexity)]
            let rows: Vec<(String, String, String, &'static str, bool, Option<ui::Pixels>, String, String)> = shown
                .iter()
                .filter_map(|m| {
                    let month = local(m.ts).map(|t| t.format("%B %Y").to_string()).unwrap_or_default();
                    let Some(media) = m.media.as_ref().filter(|x| !x.linked) else {
                        // A message with links: its first, titled by its
                        // preview when that's been loaded (a video's name).
                        let links = format::links(&m.body);
                        let url = links.first()?.clone();
                        let card = cards.get(&m.event_id).filter(|c| c.state == ui::CardState::Ready);
                        let title = card.map(|c| c.title.trim().to_owned()).filter(|t| !t.is_empty());
                        let mut detail = Vec::new();
                        if title.is_some() {
                            detail.push(url.clone());
                        }
                        detail.extend([m.sender_label().to_owned(), seen_label(m.ts)]);
                        if links.len() > 1 {
                            detail.push(format!("+{} more", links.len() - 1));
                        }
                        let thumb = card.and_then(|c| c.picture.clone());
                        return Some((m.event_id.to_string(), title.unwrap_or_else(|| url.clone()), detail.join(" · "), "LINK", false, thumb, month, url));
                    };
                    let (kind, image) = match media.kind {
                        MediaKind::Image => ("IMG", true),
                        MediaKind::Video => ("VIDEO", false),
                        MediaKind::Audio => ("AUDIO", false),
                        MediaKind::File => ("FILE", false),
                    };
                    let mut detail = vec![m.sender_label().to_owned(), seen_label(m.ts)];
                    if let Some(n) = media.size {
                        detail.push(ui::human_size(n));
                    }
                    let thumb = f.thumbs.get(&m.event_id).cloned().flatten();
                    Some((m.event_id.to_string(), timeline::plain_name(&media.name), detail.join(" · "), kind, image, thumb, month, String::new()))
                })
                .collect();
            f.thumbs.retain(|id, _| on_page.contains(id));
            f.on_page = on_page;
            (rows, pages)
        };
        self.ui(move |u| {
            // Media (pictures and videos), the other files, and links, each by month.
            let (mut media, mut other, mut links): (Vec<FileSection>, Vec<FileSection>, Vec<FileSection>) = Default::default();
            let mut sections: [Vec<(String, Vec<FileItem>)>; FILE_TABS] = Default::default();
            for (id, name, detail, kind, image, thumb, month, url) in rows {
                let item = FileItem { id: s(id), name: s(name), detail: s(detail), kind: s(kind), image, thumb: thumb.map(Image::from_rgba8).unwrap_or_default(), url: s(url) };
                let list = &mut sections[match kind {
                    "IMG" | "VIDEO" => 0,
                    "LINK" => 2,
                    _ => 1,
                }];
                match list.last_mut() {
                    Some((m, items)) if *m == month => items.push(item),
                    _ => list.push((month, vec![item])),
                }
            }
            let [m, o, l] = sections;
            for (into, from) in [(&mut media, m), (&mut other, o), (&mut links, l)] {
                into.extend(from.into_iter().map(|(title, items)| FileSection { title: s(title), items: ModelRc::new(VecModel::from(items)) }));
            }
            u.set_media_sections(ModelRc::new(VecModel::from(media)));
            u.set_file_sections(ModelRc::new(VecModel::from(other)));
            u.set_link_sections(ModelRc::new(VecModel::from(links)));
            let pages: Vec<FilesPage> = pages.iter().map(|&(p, loaded, older)| FilesPage { page: p as i32 + 1, older, older_loaded: loaded }).collect();
            u.set_files_pages(ModelRc::new(VecModel::from(pages)));
            u.set_files_loading(loading);
            u.set_files_shown(true);
        });
        self.fetch_file_thumbs();
    }

    /// Fetches small previews of the pictures and videos on the pages shown
    /// (newest first), each put in its tile as it comes. A picture already
    /// shown in the chat is used as it is.
    fn fetch_file_thumbs(&self) {
        let (key, wanted) = {
            let mut st = self.st.lock().unwrap();
            let st = &mut *st;
            let Some(f) = st.files.as_mut() else { return };
            let mut items: Vec<&HistoryItem> = f
                .items
                .iter()
                .filter(|m| f.on_page.contains(&m.event_id) && !f.thumbs.contains_key(&m.event_id) && !m.media.as_ref().is_some_and(|x| filters::hides(&m.sender, x)))
                .collect();
            items.sort_by_key(|m| std::cmp::Reverse(m.ts));
            let mut wanted = Vec::new();
            let mut have = Vec::new();
            for m in items {
                let Some(media) = m.media.as_ref() else { continue };
                if let Some(Some(px)) = st.pictures.get(&m.event_id) {
                    have.push((m.event_id.clone(), px.clone()));
                    continue;
                }
                // Small previews: the sender's own, one the server makes of
                // a plain picture, or a small encrypted picture itself (most
                // apps send no preview of one: it'd be as big). Never a big
                // file whole just to list it.
                let plain = matches!(media.source, MediaSource::Plain(_));
                let source = match media.kind {
                    MediaKind::Image | MediaKind::Video if media.thumbnail.is_some() => media.thumbnail.clone().map(|t| (t, None)),
                    MediaKind::Image if plain && media.size.is_none_or(|n| n <= MAX_SERVER_THUMBNAILED) => Some((media.source.clone(), Some(FILE_THUMB_PX))),
                    MediaKind::Image if media.size.is_some_and(|n| n <= MAX_LISTED_PICTURE_BYTES) => Some((media.source.clone(), None)),
                    _ => None,
                };
                match source {
                    Some(src) => wanted.push((m.event_id.clone(), src)),
                    None => {
                        f.thumbs.insert(m.event_id.clone(), None);
                    }
                }
            }
            for (id, px) in have {
                f.thumbs.insert(id, Some(px));
            }
            // Being fetched: not asked for twice.
            for (id, _) in &wanted {
                f.thumbs.insert(id.clone(), None);
            }
            (f.key.clone(), wanted)
        };
        if wanted.is_empty() {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(key.0).await else { return };
            for (id, (src, thumb)) in wanted {
                let (c, client, key) = (c.clone(), client.clone(), key.clone());
                tokio::spawn(async move {
                    let _slot = FILE_LIST_SLOTS.acquire().await;
                    // The list was closed, is another room's now, or was
                    // turned to another page.
                    if !c.st.lock().unwrap().files.as_ref().is_some_and(|f| f.key == key && f.on_page.contains(&id)) {
                        return;
                    }
                    // A few tries, each waiting longer: on a phone a page of
                    // previews asked for at once often has some fail, and
                    // they stayed blank until the page was looked at again.
                    let mut px = None;
                    for wait in [0u64, 2, 6] {
                        if wait > 0 {
                            tokio::time::sleep(Duration::from_secs(wait)).await;
                            if !c.st.lock().unwrap().files.as_ref().is_some_and(|f| f.key == key && f.on_page.contains(&id)) {
                                return;
                            }
                        }
                        let fetch = timeline::download_in(&client, &key.1, &src, thumb);
                        let got = if wait > 0 {
                            tokio::time::timeout(PATIENT_PREVIEW, whisker_core::media_fetch::with_progress(Default::default(), fetch))
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("the server took too long to answer")))
                        } else {
                            fetch.await
                        };
                        match got {
                            Ok(b) => {
                                px = tokio::task::spawn_blocking(move || decode(&b, 360, 360, true)).await.ok().flatten();
                                break;
                            }
                            Err(e) => tracing::debug!("couldn't fetch a file preview: {e:#}"),
                        }
                    }
                    let Some(px) = px else { return };
                    {
                        let mut st = c.st.lock().unwrap();
                        let Some(f) = st.files.as_mut().filter(|f| f.key == key && f.on_page.contains(&id)) else { return };
                        f.thumbs.insert(id.clone(), Some(px.clone()));
                    }
                    let id = id.to_string();
                    c.ui(move |u| {
                        // Into its tile, in whichever month it's under.
                        for sections in [u.get_media_sections(), u.get_file_sections(), u.get_link_sections()] {
                            for sec in sections.iter() {
                                if let Some(i) = (0..sec.items.row_count()).find(|&i| sec.items.row_data(i).is_some_and(|f| f.id == id))
                                    && let Some(mut row) = sec.items.row_data(i)
                                {
                                    row.thumb = Image::from_rgba8(px);
                                    sec.items.set_row_data(i, row);
                                    return;
                                }
                            }
                        }
                    });
                });
            }
        });
    }

    /// Opens a web link in the browser, unless the open account uses a
    /// proxy: the browser doesn't, so the site would see your real address
    /// (for an account kept behind Tor, the one thing it's hiding). Then
    /// the link is copied instead, to paste into Tor Browser or the like.
    async fn open_web_link(&self, url: String) {
        let account = self.st.lock().unwrap().account;
        let proxied = match account {
            Some(a) => self.mgr.details(a).await.and_then(|d| d.1).is_some(),
            None => false,
        };
        if proxied {
            self.ui(move |u| u.invoke_copy_text(s(url)));
            self.status("Link copied, not opened: this account uses a proxy and your browser doesn't, so the site would see your real address. Paste it into a browser that uses the same proxy (Tor Browser for Tor).");
        } else {
            open_link(&url);
        }
    }

    /// "Load older messages": loaded ones above what's drawn first, then
    /// the server's.
    async fn load_older(&self) {
        let Some(key) = self.current() else { return };
        if self.st.lock().unwrap().window.get(&key).is_some_and(|w| w.above > 0) {
            return self.window_up().await;
        }
        self.fetch_older().await;
    }

    /// Fetches older messages of the open room from its server (pages that
    /// bring nothing new are stepped over), and draws them.
    async fn fetch_older(&self) {
        let Some((key, room)) = self.current_room().await else { return };
        let Some(Some(mut token)) = self.st.lock().unwrap().older.get(&key).cloned() else { return };
        if self.st.lock().unwrap().older_failed.get(&key).is_some_and(|t| t.elapsed() < OLDER_RETRY) {
            return;
        }
        self.ui(|u| u.set_loading_history(true));
        // Pages holding only what's already here (or only reactions and
        // edits) are stepped over, so scrolling up doesn't stop at them.
        for _ in 0..20 {
            match timeline::history(&room, Some(token.clone()), PAGE).await {
                Ok(page) => {
                    let added = self.merge(&key, page.items);
                    // What came is drawn, above what's there.
                    if let Some(w) = self.st.lock().unwrap().window.get_mut(&key) {
                        w.shown = w.shown() + added;
                    }
                    self.merge_reactions(&key, page.reactions);
                    self.merge_votes(&key, page.votes);
                    self.forget_deleted(&key, &page.gone);
                    let next = page.older.filter(|t| *t != token);
                    {
                        let mut st = self.st.lock().unwrap();
                        st.older_failed.remove(&key);
                        st.older.insert(key.clone(), next.clone());
                    }
                    match next {
                        Some(t) if added == 0 && self.current().as_ref() == Some(&key) => token = t,
                        _ => break,
                    }
                }
                // Quietly: a server in the room may be down. Scrolling up
                // tries again after a while.
                Err(e) => {
                    tracing::info!("couldn't load older messages of {}: {e:#}", key.1);
                    self.st.lock().unwrap().older_failed.insert(key.clone(), Instant::now());
                    break;
                }
            }
        }
        self.show_messages().await;
        self.ui(|u| u.set_loading_history(false));
        self.trim_newest(&key).await;
    }

    /// `text` as `account` sends it: Settings → Writing, and the account's
    /// own style and rules (see its page in Settings).
    fn written(&self, account: Option<AccountId>, text: &str) -> String {
        let (fix, unify) = {
            let st = self.settings.lock().unwrap();
            (st.light_fixes, st.unify_writing)
        };
        let (style, own) = {
            let st = self.st.lock().unwrap();
            let w = account.and_then(|a| st.writing.get(&a).cloned()).unwrap_or_default();
            // The account's own rules first, then the list of the vault it's kept in.
            let vault = account.and_then(|a| st.account_vaults.get(&a)).and_then(|v| st.own_words.get(v)).map(|t| writing::Words::parse(t)).unwrap_or_default();
            (w.style(unify), writing::Words::parse(&w.words).then(vault))
        };
        // The names of people picked to mention stay as they are, so they're still linked.
        let keep: Vec<String> = self.st.lock().unwrap().mentions.iter().map(|(n, _)| n.clone()).collect();
        writing::tidy_keeping(text, fix, style.as_ref(), &own, &keep)
    }

    async fn send(&self, text: String) {
        let text = emoji::replace_open_shortcodes(text.trim());
        // Settings → Writing, done quietly as it goes out.
        let account = self.st.lock().unwrap().account;
        let text = self.written(account, &text);
        let Some((key, room)) = self.current_room().await else {
            return;
        };
        // What's sent shows at the end: back there from further up.
        if !text.is_empty() || !self.st.lock().unwrap().pending_files.is_empty() {
            self.jump_latest().await;
            self.ui(|u| u.set_last_read_seen(true));
        }
        // Files waiting to go: the text is their caption.
        let files = {
            let mut st = self.st.lock().unwrap();
            if st.editing.is_none() {
                std::mem::take(&mut st.pending_files)
            } else {
                Vec::new()
            }
        };
        // "/hidden" with files waiting: they go as hidden events, the rest
        // of the text their caption.
        let (hidden, text) = match text.strip_prefix("/hidden") {
            Some(rest) if !files.is_empty() && (rest.is_empty() || rest.starts_with(' ')) => (true, rest.trim().to_owned()),
            _ => (false, text),
        };
        if !files.is_empty() {
            let reply_to = self.st.lock().unwrap().reply_to.take();
            self.ui(|u| {
                u.set_reply_to(s(""));
                u.set_pending_files(ModelRc::default());
                u.set_stick_bottom(true);
            });
            if self.st.lock().unwrap().typing_sent.take().is_some() {
                let r = room.clone();
                tokio::spawn(async move { r.typing_notice(false).await });
            }
            #[cfg(target_os = "android")]
            let picked = files.clone();
            self.send_files(room, files, text, reply_to, hidden).await;
            #[cfg(target_os = "android")]
            droid::release_picked(&picked);
            return;
        }
        if text.is_empty() {
            return;
        }
        // Only `:name:` of one of your stickers: that sticker.
        let sticker = {
            let st = self.st.lock().unwrap();
            if st.editing.is_none() { st.stickers.iter().map(|(_, x)| x).find(|x| stickers::find(std::slice::from_ref(x), &text).is_some()).cloned() } else { None }
        };
        if let Some(sticker) = sticker {
            self.post_sticker(&room, sticker).await;
            return;
        }
        // "/typst …": sent typeset, as a picture (when Typst is on).
        if let Some(src) = text.strip_prefix("/typst").filter(|r| r.starts_with([' ', '\n']))
            && self.settings.lock().unwrap().typst
            && self.st.lock().unwrap().editing.is_none()
        {
            let src = src.trim().to_owned();
            self.send_typst(&room, src, text.clone()).await;
            return;
        }
        // "/hidden text": sent as an event other apps don't show.
        if let Some(rest) = text.strip_prefix("/hidden ").map(str::trim).filter(|r| !r.is_empty())
            && self.st.lock().unwrap().editing.is_none()
        {
            self.ui(|u| u.set_stick_bottom(true));
            let shown = self.settings.lock().unwrap().show_hidden;
            match timeline::send_hidden(&room, rest, None, None).await {
                Ok(_) if shown => self.status(""),
                Ok(_) => self.status("Sent as a hidden event: only apps that show hidden events see it (Settings → Show hidden events)."),
                Err(e) => self.status(format!("Couldn't send the hidden event: {e:#}")),
            }
            return;
        }
        // The clear command opens its confirmation instead of being posted.
        let clear = self.settings.lock().unwrap().clear_command.trim().to_owned();
        if !clear.is_empty() && text.eq_ignore_ascii_case(&clear) && self.st.lock().unwrap().editing.is_none() {
            // Moderators clear everyone's; anyone else clears their own.
            match clear_rights(&room).await {
                (true, _) => self.ui(|u| {
                    u.set_clear_own(false);
                    u.set_clear_open(true);
                }),
                (false, true) => self.ui(|u| {
                    u.set_clear_own(true);
                    u.set_clear_open(true);
                }),
                _ => self.status("This room doesn't let you delete messages."),
            }
            return;
        }
        if self.st.lock().unwrap().typing_sent.take().is_some() {
            let r = room.clone();
            tokio::spawn(async move { r.typing_notice(false).await });
        }
        let (reply_to, editing) = {
            let mut st = self.st.lock().unwrap();
            (st.reply_to.take(), st.editing.take())
        };
        self.ui(|u| {
            u.set_reply_to(s(""));
            u.set_pending_files(ModelRc::default());
            u.set_editing(s(""));
            u.set_status(s(""));
        });

        if let Some(target) = editing {
            // A picture, video or file: its caption changes, the file stays.
            let file = self.find(&key, target.as_str()).is_some_and(|m| m.media.as_ref().is_some_and(|x| !x.linked));
            let done = if file { timeline::edit_caption(&room, &target, &text).await } else { timeline::edit_text(&room, &target, &text).await };
            if let Err(e) = done {
                self.status(format!("Not saved: {e:#}"));
            }
            return;
        }
        // A file's link goes as that file, nothing uploaded.
        if let Some(link) = files::parse_link(&text)
            && self.send_file_link(&room, link, reply_to.as_deref()).await
        {
            return;
        }
        if let Some(cmd) = ModAction::parse_command(&text) {
            match cmd {
                Ok(action) => match action.apply(&room).await {
                    Ok(()) => self.status(format!("Done: {action}")),
                    Err(e) => self.status(format!("Failed: {e}")),
                },
                Err(e) => self.status(format!("{e}")),
            }
            return;
        }
        // Show it straight away (dimmed), then swap in the server's copy.
        let me = room.own_user_id().to_owned();
        let account = self.mgr.accounts().await.into_iter().find(|a| a.id == key.0);
        // As the server's copy will show it: your name and picture in this
        // room (always saved here), else your account's. The account's could
        // still be loading, which left the name and picture blank until the
        // server's copy came.
        let mine = timeline::member_profile(&room, &me).await;
        let local = OwnedEventId::try_from(format!("{}{}", timeline::LOCAL_ECHO, &whisker_core::vault::random_secret()[..12]))
            .expect("valid local event id");
        // People picked from @-suggestions, still named in the text.
        let picked: Vec<(String, OwnedUserId)> = {
            let mut st = self.st.lock().unwrap();
            // The box was emptied as it went.
            st.draft.clear();
            std::mem::take(&mut st.mentions)
        }
        .into_iter().filter(|(n, _)| text.contains(n.as_str())).collect();
        let item = HistoryItem {
            bot: false,
            event_id: local.clone(),
            sender: me,
            sender_name: mine.0.or_else(|| account.as_ref().and_then(|a| a.profile_name.clone())),
            sender_avatar: mine.1.or_else(|| account.and_then(|a| a.avatar)),
            body: text.clone(),
            ts: matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now(),
            reply_to: reply_to.clone(),
            media: None,
            edited: false,
            notice: false,
            member: None,
            thread: None,
            pills: picked.iter().map(|(n, u)| (n.clone(), u.to_string())).collect(),

            shield: None,
            details: Vec::new(),
            dev_only: false,
            poll: None,
        };
        self.merge(&key, vec![item]);
        self.ui(|u| u.set_stick_bottom(true));
        self.append_last(&key).await;

        // Picked @-mentions become links (pills in other apps) and are
        // listed in the message so those people get notified.
        match timeline::send_text(&room, &text, reply_to.as_deref(), &picked).await {
            Ok(real) => self.settle_echo(&key, &local, Some(real)).await,
            Err(e) => {
                self.settle_echo(&key, &local, None).await;
                self.status(format!("Not sent: {e:#}"));
                // Give the text back so nothing is lost.
                self.ui(move |u| {
                    if u.get_draft().is_empty() {
                        u.set_draft(s(text));
                    }
                });
            }
        }
    }

    /// Sends the file a pasted link points at as a picture, video or file
    /// message, without uploading it again. False when the link isn't to a
    /// file (or to a message this account can't see), so it goes as text.
    async fn send_file_link(&self, room: &matrix_sdk::Room, link: FileLink, reply_to: Option<&matrix_sdk::ruma::EventId>) -> bool {
        let client = room.client();
        match link {
            FileLink::Media(mxc) => {
                self.status("Sending the file…");
                let file = match files::probe(&client, &mxc).await {
                    Ok(f) => f,
                    Err(e) => {
                        self.status(format!("Couldn't open that file link: {e:#}"));
                        let text = mxc.to_string();
                        self.ui(move |u| {
                            if u.get_draft().is_empty() {
                                u.set_draft(s(text));
                            }
                        });
                        return true;
                    }
                };
                // A picture's or video's size (so it gets its space before
                // it loads), a video's length, and its preview frame.
                let mut details = files::Details::default();
                match file.kind() {
                    MediaKind::Image if file.size.is_none_or(|n| n <= MAX_LINKED_PICTURE_BYTES) => {
                        details.size = timeline::download(&client, &MediaSource::Plain(mxc.clone()), None).await.ok().and_then(|b| {
                            image::ImageReader::new(std::io::Cursor::new(b)).with_guessed_format().ok()?.into_dimensions().ok()
                        });
                    }
                    MediaKind::Video => {
                        self.status("Reading the video…");
                        let posters = self.settings.lock().unwrap().link_posters;
                        if let Some((info, poster)) = files::look_at_video(&client, &mxc, posters).await {
                            details.size = Some((info.width, info.height));
                            details.duration = info.duration;
                            if let Some(p) = poster {
                                self.status("Sending the preview frame…");
                                details.thumbnail = files::upload_poster(&client, &p).await.inspect_err(|e| tracing::warn!("couldn't upload the preview frame: {e:#}")).ok();
                            }
                        }
                    }
                    _ => {}
                }
                match files::send_linked(room, &mxc, &file, &details, reply_to).await {
                    Ok(_) => self.status(""),
                    Err(e) => self.status(format!("Not sent: {e:#}")),
                }
                true
            }
            FileLink::Event(from, event) => {
                let from = match OwnedRoomId::try_from(from.as_str()) {
                    Ok(id) => Some(id),
                    Err(_) => match matrix_sdk::ruma::OwnedRoomAliasId::try_from(from.as_str()) {
                        Ok(alias) => client.resolve_room_alias(&alias).await.ok().map(|r| r.room_id),
                        Err(_) => None,
                    },
                };
                let Some(from) = from.and_then(|id| client.get_room(&id)) else { return false };
                let opts = self.settings.lock().unwrap().upload.clone();
                self.status("Sending the file…");
                match files::share_file_of(&from, &event, room, reply_to, &opts).await {
                    Ok(Some(_)) => {
                        self.status("");
                        true
                    }
                    Ok(None) => {
                        self.status("");
                        false
                    }
                    Err(e) => {
                        // Not sent as the link either: say why, and give the text back.
                        self.status(format!("Not sent: {e:#}"));
                        let text = format!("https://matrix.to/#/{}/{event}", from.room_id());
                        self.ui(move |u| {
                            if u.get_draft().is_empty() {
                                u.set_draft(s(text));
                            }
                        });
                        true
                    }
                }
            }
        }
    }

    /// Replaces a locally shown message with the server's copy (`real`), or
    /// drops it (`None`: sending failed, or the copy arrived through sync first).
    async fn settle_echo(&self, key: &RoomKey, local: &OwnedEventId, real: Option<OwnedEventId>) {
        let keep = {
            let mut st = self.st.lock().unwrap();
            let Some(list) = st.messages.get_mut(key) else { return };
            let synced = real.as_ref().is_some_and(|r| list.iter().any(|m| &m.event_id == r));
            match (real, synced) {
                (Some(real), false) => {
                    if let Some(m) = list.iter_mut().find(|m| &m.event_id == local) {
                        m.event_id = real.clone();
                    }
                    Some(real)
                }
                _ => {
                    list.retain(|m| &m.event_id != local);
                    None
                }
            }
        };
        if self.current().as_ref() != Some(key) {
            return;
        }
        let row = match &keep {
            Some(real) => self.rows(key).await.into_iter().find(|r| &r.item.event_id == real),
            None => None,
        };
        let (px, local) = (self.avatars.clone(), local.to_string());
        self.ui(move |_| {
            ui::with(|m| {
                let Some(i) = ui::index_of(&m.messages, &local) else { return };
                match &row {
                    Some(r) => {
                        let item = m.message(r, &px);
                        m.messages.set_row_data(i, item);
                    }
                    None => {
                        m.messages.remove(i);
                    }
                }
            });
        });
    }

    /// Picks files to send. They wait above the message box, so a caption
    /// can be typed (and a reply picked) first; Enter sends them.
    async fn attach(&self) {
        if self.current_room().await.is_none() {
            return;
        }
        let paths = pick_paths("Send files", &[], true).await;
        if paths.is_empty() {
            return;
        }
        self.st.lock().unwrap().pending_files.extend(paths);
        self.show_pending_files();
        // Not on a phone: the keyboard would cover the files just added.
        self.ui(|u| {
            if !u.global::<Prefs>().get_touch() {
                u.set_focus_request(u.get_focus_request() + 1);
            }
        });
    }

    /// Opens the room's whole description in a window of its own, with
    /// its formatting (big rooms keep pages of rules there).
    async fn open_topic(&self) {
        let shown = self.read(|u| (u.get_current_room_name().to_string(), u.get_current_room_topic_full().to_string())).await;
        let (name, mut text) = shown.unwrap_or_default();
        if let Some((_, room)) = self.current_room().await {
            let full = whisker_core::rooms::topic(&room).await;
            if !full.trim().is_empty() {
                text = full;
            }
        }
        self.ui(move |u| {
            let text = if text.trim().is_empty() { "This room has no description.".to_owned() } else { text };
            u.set_topic_title(s(name));
            u.set_topic_blocks(ui::blocks(&text));
            u.set_topic_text(s(text));
            u.set_topic_open(true);
        });
    }

    /// Saves the picture whose menu was used as a sticker called `name`.
    /// "Create a poll": `answers` one per line.
    async fn create_poll(&self, question: String, answers: String, disclosed: bool, multi: bool) {
        let Some(key) = self.current() else { return };
        let Some(room) = self.mgr.client(key.0).await.and_then(|c| c.get_room(&key.1)) else { return };
        let answers: Vec<String> = answers.lines().map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned).collect();
        let max = if multi { answers.len() } else { 1 };
        self.ui(|u| u.set_poll_error(s("")));
        match whisker_core::polls::send_poll(&room, &question, &answers, disclosed, max).await {
            Ok(_) => self.ui(|u| u.set_poll_open(false)),
            Err(e) => {
                let e = format!("{e:#}");
                self.ui(move |u| u.set_poll_error(s(e)));
            }
        }
    }

    async fn save_sticker(&self, name: String) {
        let Some(media) = self.st.lock().unwrap().sticker_from.clone() else { return };
        if self.st.lock().unwrap().sticker_as_emoji {
            return self.save_emoji(name, media).await;
        }
        let sticker = match Sticker::from_media(&name, &media) {
            Ok(x) => x,
            Err(e) => {
                let m = format!("{e:#}");
                return self.ui(move |u| u.set_sticker_error(s(m)));
            }
        };
        let Some(vault) = self.spell_vault().await else {
            return self.ui(|u| u.set_sticker_error(s("Unlock an account first.")));
        };
        let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::VAULT_KEY).await.unwrap_or_default();
        list.retain(|x| x.name != sticker.name);
        list.push(sticker.clone());
        list.sort_by(|a, b| a.name.cmp(&b.name));
        if let Err(e) = self.mgr.set_extra(&vault, stickers::VAULT_KEY, &list).await {
            let m = format!("Couldn't save it: {e:#}");
            return self.ui(move |u| u.set_sticker_error(s(m)));
        }
        // A new file under this name: the old one kept isn't it.
        let _ = self.mgr.set_extra(&vault, &stickers::file_key(&sticker.name), &serde_json::Value::Null).await;
        {
            let mut st = self.st.lock().unwrap();
            st.vault_stickers.entry(vault).or_default().0 = list;
            st.sticker_pics.remove(&sticker.name);
            st.sticker_from = None;
        }
        self.ui(|u| u.set_sticker_save_open(false));
        self.status(format!("Saved as :{}: (type it to send it)", sticker.name));
        self.sticker_vault_changed(true);
    }

    /// Saves `media` as a custom emoji called `name`: a plain file (an
    /// encrypted picture is uploaded again as a plain copy, its metadata
    /// taken out).
    async fn save_emoji(&self, name: String, mut media: timeline::Media) {
        let fail = |m: String| self.ui(move |u| u.set_sticker_error(s(m)));
        if stickers::clean_name(&name).is_none() {
            return fail("Use letters, numbers, - or _ for the name.".into());
        }
        let Some(vault) = self.spell_vault().await else { return fail("Unlock an account first.".into()) };
        if matches!(media.source, MediaSource::Encrypted(_)) {
            let Some(account) = self.st.lock().unwrap().account else { return };
            let Some(client) = self.mgr.client(account).await else { return };
            self.ui(|u| u.set_sticker_error(s("Uploading a plain copy…")));
            let bytes = match timeline::download(&client, &media.source, None).await {
                Ok(b) => b,
                Err(e) => return fail(format!("Couldn't get the picture: {e:#}")),
            };
            let (name2, opts) = (media.name.clone(), self.settings.lock().unwrap().upload.clone());
            let Ok(prepared) = tokio::task::spawn_blocking(move || whisker_core::upload::prepare(&name2, bytes, &opts, None)).await else { return };
            if let Some(why) = prepared.unclean {
                return fail(format!("Not saved: {why}."));
            }
            match client.media().upload(&prepared.mime, prepared.data, None).await {
                Ok(r) => {
                    media.source = MediaSource::Plain(r.content_uri);
                    media.mime = Some(prepared.mime.to_string());
                }
                Err(e) => return fail(format!("Couldn't upload it: {e}")),
            }
        }
        let emoji = match Sticker::from_media(&name, &media) {
            Ok(x) => x,
            Err(e) => return fail(format!("{e:#}")),
        };
        let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::EMOJI_KEY).await.unwrap_or_default();
        list.retain(|x| x.name != emoji.name);
        list.push(emoji.clone());
        list.sort_by(|a, b| a.name.cmp(&b.name));
        if let Err(e) = self.mgr.set_extra(&vault, stickers::EMOJI_KEY, &list).await {
            return fail(format!("Couldn't save it: {e:#}"));
        }
        let _ = self.mgr.set_extra(&vault, &stickers::file_key(&format!("emoji:{}", emoji.name)), &serde_json::Value::Null).await;
        {
            let mut st = self.st.lock().unwrap();
            st.vault_stickers.entry(vault).or_default().1 = list;
            st.sticker_pics.remove(&format!("emoji:{}", emoji.name));
            st.sticker_from = None;
        }
        self.ui(|u| u.set_sticker_save_open(false));
        self.status(format!("Saved as the emoji :{}: (type it in a message, or react with it)", emoji.name));
        self.sticker_vault_changed(true);
    }

    /// Notes which vault each signed-in account is kept in.
    async fn note_account_vaults(&self) {
        let map: HashMap<AccountId, VaultId> = self.mgr.accounts().await.into_iter().map(|a| (a.id, a.vault)).collect();
        self.st.lock().unwrap().account_vaults = map;
        self.load_bookmarks().await;
    }

    /// Shows only the open account's vault's stickers and emoji, when that
    /// vault changed (or always, with `force`, after the lists did).
    fn sticker_vault_changed(&self, force: bool) {
        {
            let mut st = self.st.lock().unwrap();
            // Deleting a message never deletes a saved sticker's file
            // (every vault's, not only the open one's).
            whisker_core::anoncat::keep_files(st.vault_stickers.values().flat_map(|(a, b)| a.iter().chain(b)).filter_map(Sticker::file_mxc));
            let vault = st.account.and_then(|a| st.account_vaults.get(&a).cloned());
            if !force && vault == st.sticker_vault {
                return;
            }
            let (kept, emoji) = vault.as_ref().and_then(|v| st.vault_stickers.get(v).cloned()).unwrap_or_default();
            st.stickers = vault.iter().flat_map(|v| kept.iter().map(move |x| (v.clone(), x.clone()))).collect();
            st.emoji = vault.iter().flat_map(|v| emoji.iter().map(move |x| (v.clone(), x.clone()))).collect();
            if vault != st.sticker_vault {
                // Pictures are kept by name, and names repeat across vaults.
                st.sticker_pics.clear();
                st.sticker_failed_at.clear();
                st.emoji_checked.clear();
            }
            st.sticker_vault = vault;
        }
        self.emoji_changed();
    }

    /// Your custom emoji changed (or were loaded): messages and reactions
    /// use the new list, and the React menu shows them.
    fn emoji_changed(&self) {
        let list: Vec<(String, String)> = self.st.lock().unwrap().emoji.iter().filter_map(|(_, x)| Some((x.name.clone(), x.mxc()?.to_string()))).collect();
        timeline::set_custom_emoji(list);
        self.show_stickers();
        self.show_quick_reactions();
    }

    /// The React menu: the usual few, then your custom emoji.
    fn show_quick_reactions(&self) {
        let (custom, missing): (Vec<(String, String, Option<Pixels>)>, bool) = {
            let st = self.st.lock().unwrap();
            let custom = st.emoji.iter().filter_map(|(_, x)| Some((x.name.clone(), x.mxc()?.to_string(), st.sticker_pics.get(&format!("emoji:{}", x.name)).cloned().flatten()))).collect();
            (custom, st.emoji.iter().any(|(_, x)| !st.sticker_pics.contains_key(&format!("emoji:{}", x.name))))
        };
        // Their pictures, without waiting for the sticker panel to be opened
        // (shown again once they're in).
        if missing {
            self.load_sticker_pics();
        }
        self.ui(move |u| {
            let mut quick = quick_reactions();
            quick.extend(custom.iter().map(|(name, mxc, px)| QuickReaction {
                emoji: s(mxc),
                face: s(name),
                label: s(format!(":{name}:")),
                icon: px.clone().map(Image::from_rgba8).unwrap_or_default(),
            }));
            u.set_quick_reactions(ModelRc::new(VecModel::from(quick)));
        });
    }

    async fn remove_sticker(&self, name: String) {
        if let Some(name) = name.strip_prefix("emoji:") {
            let vault = self.st.lock().unwrap().emoji.iter().find(|(_, x)| x.name == name).map(|(v, _)| v.clone());
            if let Some(vault) = vault {
                let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::EMOJI_KEY).await.unwrap_or_default();
                list.retain(|x| x.name != name);
                if let Err(e) = self.mgr.set_extra(&vault, stickers::EMOJI_KEY, &list).await {
                    return self.status(format!("Couldn't remove it: {e:#}"));
                }
                let _ = self.mgr.set_extra(&vault, &stickers::file_key(&format!("emoji:{name}")), &serde_json::Value::Null).await;
                self.st.lock().unwrap().vault_stickers.entry(vault).or_default().1 = list;
            }
            return self.sticker_vault_changed(true);
        }
        let vault = self.st.lock().unwrap().stickers.iter().find(|(_, x)| x.name == name).map(|(v, _)| v.clone());
        if let Some(vault) = vault {
            let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::VAULT_KEY).await.unwrap_or_default();
            list.retain(|x| x.name != name);
            if let Err(e) = self.mgr.set_extra(&vault, stickers::VAULT_KEY, &list).await {
                return self.status(format!("Couldn't remove it: {e:#}"));
            }
            let _ = self.mgr.set_extra(&vault, &stickers::file_key(&name), &serde_json::Value::Null).await;
            self.st.lock().unwrap().vault_stickers.entry(vault).or_default().0 = list;
        }
        self.sticker_vault_changed(true);
    }

    async fn open_stickers(&self) {
        self.show_stickers();
        self.ui(|u| u.set_stickers_open(true));
    }

    /// Sends a sticker from the picker.
    async fn send_sticker(&self, name: String) {
        // A custom emoji: into the message being written.
        if let Some(name) = name.strip_prefix("emoji:") {
            let tag = format!(":{name}: ");
            self.ui(move |u| {
                let mut d = u.get_draft().to_string();
                if !d.is_empty() && !d.ends_with(' ') {
                    d.push(' ');
                }
                d.push_str(&tag);
                u.set_draft(s(&d));
                u.set_cursor_at(d.len() as i32);
                u.set_cursor_request(u.get_cursor_request() + 1);
                u.set_stickers_open(false);
            });
            return;
        }
        let Some((_, room)) = self.current_room().await else { return };
        let sticker = self.st.lock().unwrap().stickers.iter().find(|(_, x)| x.name == name).map(|(_, x)| x.clone());
        self.ui(|u| u.set_stickers_open(false));
        if let Some(sticker) = sticker {
            self.post_sticker(&room, sticker).await;
        }
    }

    /// Typesets `src` and posts it as a picture (as a reply when one is
    /// being written), its source as the picture's text for apps that show
    /// no pictures. On failure the message goes back in the box.
    async fn send_typst(&self, room: &matrix_sdk::Room, src: String, typed: String) {
        let give_back = |c: &Self, why: String| {
            c.status(format!("Not sent: {why}"));
            let typed = typed.clone();
            c.ui(move |u| {
                if u.get_draft().is_empty() {
                    u.set_draft(s(&typed));
                }
            });
        };
        self.status("Typesetting…");
        let img = match typeset::render_async(src.clone()).await {
            Ok(i) => i,
            Err(e) => return give_back(self, e),
        };
        let Some(png) = tokio::task::spawn_blocking(move || typeset::png(&img)).await.ok().flatten() else {
            return give_back(self, "the picture couldn't be made".into());
        };
        let opts = self.settings.lock().unwrap().upload.clone();
        let Ok(prepared) = tokio::task::spawn_blocking(move || whisker_core::upload::prepare("typst.png", png, &opts, None)).await else { return };
        let reply_to = self.st.lock().unwrap().reply_to.take();
        self.ui(|u| {
            u.set_reply_to(s(""));
            u.set_stick_bottom(true);
        });
        self.status("Sending…");
        let sent = match whisker_core::upload::upload(room, prepared, false, |_| {}).await {
            Ok(mut m) => {
                // Its text is the source (what apps without pictures show,
                // and a picture's description), as a caption: the file's
                // name stays in `filename`, or Element shows a file to
                // download instead of the picture (see docs/CLIENT_COMPAT.md).
                if let matrix_sdk::ruma::events::room::message::MessageType::Image(c) = &mut m {
                    let name = std::mem::replace(&mut c.body, src.chars().take(4000).collect());
                    c.filename = Some(name);
                }
                whisker_core::upload::post_reply(room, m, reply_to.as_deref()).await.map(drop)
            }
            Err(e) => Err(e),
        };
        match sent {
            Ok(()) => self.status(""),
            Err(e) => give_back(self, format!("{e:#}")),
        }
    }

    /// Posts a sticker, as a reply when one is being written.
    async fn post_sticker(&self, room: &matrix_sdk::Room, sticker: Sticker) {
        let reply_to = self.st.lock().unwrap().reply_to.take();
        self.ui(|u| {
            u.set_reply_to(s(""));
            u.set_stick_bottom(true);
        });
        let always_encrypt = self.settings.lock().unwrap().upload.always_encrypt;
        let kept = self.kept_file(&sticker.name).await;
        let sent = match whisker_core::stickers::for_room(room, &sticker, always_encrypt, kept).await.and_then(|s| s.message()) {
            Ok(m) => whisker_core::upload::post_reply(room, m, reply_to.as_deref()).await.map(drop),
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            self.status(format!("Couldn't send the sticker: {e:#}"));
        }
    }

    /// The picker's rows, loading pictures not seen yet.
    fn show_stickers(&self) {
        // (name, picture, is a custom emoji)
        let (rows, missing): (Vec<(String, Option<Pixels>, bool)>, bool) = {
            let st = self.st.lock().unwrap();
            let mut rows: Vec<(String, Option<Pixels>, bool)> = st.stickers.iter().map(|(_, x)| (x.name.clone(), st.sticker_pics.get(&x.name).cloned().flatten(), false)).collect();
            rows.extend(st.emoji.iter().map(|(_, x)| (x.name.clone(), st.sticker_pics.get(&format!("emoji:{}", x.name)).cloned().flatten(), true)));
            let missing = st.stickers.iter().any(|(_, x)| !st.sticker_pics.contains_key(&x.name)) || st.emoji.iter().any(|(_, x)| !st.sticker_pics.contains_key(&format!("emoji:{}", x.name)));
            (rows, missing)
        };
        if missing {
            self.load_sticker_pics();
        }
        self.ui(move |u| {
            let items: Vec<StickerItem> = rows.iter().map(|(n, p, e)| StickerItem { name: s(n), picture: p.clone().map(Image::from_rgba8).unwrap_or_default(), emoji: *e }).collect();
            u.set_stickers(ModelRc::new(VecModel::from(items)));
        });
    }

    /// The vault a saved sticker (`name`) or emoji (`emoji:name`) is in.
    fn sticker_vault_of(&self, shown_as: &str) -> Option<VaultId> {
        let st = self.st.lock().unwrap();
        match shown_as.strip_prefix("emoji:") {
            Some(n) => st.emoji.iter().find(|(_, x)| x.name == n).map(|(v, _)| v.clone()),
            None => st.stickers.iter().find(|(_, x)| x.name == shown_as).map(|(v, _)| v.clone()),
        }
    }

    /// A saved sticker's or emoji's file, as kept in its vault.
    async fn kept_file(&self, shown_as: &str) -> Option<Vec<u8>> {
        let vault = self.sticker_vault_of(shown_as)?;
        let packed: String = self.mgr.extra(&vault, &stickers::file_key(shown_as)).await?;
        stickers::unpack(&packed)
    }

    /// A custom emoji's file uploaded again from the vault's copy, and the
    /// emoji pointed at it: its file on the server was deleted (anoncat
    /// deletes yours when you take back a reaction carrying it). Messages
    /// and reactions sent before keep the old address.
    async fn reupload_emoji(&self, name: &str) -> bool {
        let shown_as = format!("emoji:{name}");
        let (Some(vault), Some(bytes)) = (self.sticker_vault_of(&shown_as), self.kept_file(&shown_as).await) else { return false };
        let Some(account) = self.st.lock().unwrap().account else { return false };
        let Some(client) = self.mgr.client(account).await else { return false };
        let mut list: Vec<Sticker> = self.mgr.extra(&vault, stickers::EMOJI_KEY).await.unwrap_or_default();
        let Some(e) = list.iter_mut().find(|x| x.name == name) else { return false };
        let up = match stickers::upload_plain(&client, e, bytes).await {
            Ok(u) => u,
            Err(e) => {
                tracing::info!("couldn't upload :{name}: again ({e:#})");
                return false;
            }
        };
        let Ok(source) = serde_json::to_value(MediaSource::Plain(up)) else { return false };
        e.source = source;
        if self.mgr.set_extra(&vault, stickers::EMOJI_KEY, &list).await.is_err() {
            return false;
        }
        self.st.lock().unwrap().vault_stickers.entry(vault).or_default().1 = list;
        self.sticker_vault_changed(true);
        true
    }

    /// Downloads the pictures of stickers not shown yet, then shows them.
    fn load_sticker_pics(&self) {
        // (where its picture is kept, the sticker or emoji)
        let want: Vec<(String, Sticker)> = {
            let st = self.st.lock().unwrap();
            st.stickers
                .iter()
                .map(|(_, x)| (x.name.clone(), x))
                .chain(st.emoji.iter().map(|(_, x)| (format!("emoji:{}", x.name), x)))
                .filter(|(k, _)| !st.sticker_pics.contains_key(k))
                .filter(|(k, _)| st.sticker_failed_at.get(k).is_none_or(|t| t.elapsed() >= RETRY_FAILED_PREVIEW))
                .map(|(k, x)| (k, x.clone()))
                .collect()
        };
        let Some(account) = self.st.lock().unwrap().account else { return };
        if want.is_empty() {
            return;
        }
        let from = self.st.lock().unwrap().sticker_vault.clone();
        // Marked as loading (no picture yet) so they're asked for once.
        for (k, _) in &want {
            self.st.lock().unwrap().sticker_pics.insert(k.clone(), None);
        }
        let c = self.clone();
        self.spawn(async move {
            // Kept in the vault: shown from there, without the server.
            let mut want_online = Vec::new();
            for (k, x) in want {
                let kept: Option<String> = match &from {
                    Some(v) => c.mgr.extra(v, &stickers::file_key(&k)).await,
                    None => None,
                };
                let px = match kept.and_then(|p| stickers::unpack(&p)) {
                    Some(b) => tokio::task::spawn_blocking(move || decode(&b, 96, 96, false)).await.ok().flatten(),
                    None => None,
                };
                match px {
                    Some(p) => {
                        let mut st = c.st.lock().unwrap();
                        if st.sticker_vault != from {
                            return;
                        }
                        st.sticker_pics.insert(k.clone(), Some(p));
                        st.sticker_failed_at.remove(&k);
                        // An emoji's file is checked on the server too (once a
                        // run): a reaction is its file, so it must be there.
                        if k.starts_with("emoji:") && st.emoji_checked.insert(k.clone()) {
                            want_online.push((k, x, true));
                        }
                    }
                    None => want_online.push((k, x, false)),
                }
            }
            c.show_stickers();
            c.show_quick_reactions();
            let want = want_online;
            if want.is_empty() {
                return;
            }
            // Asked for as a vault unlocks, before its accounts are back
            // online: they're waited for. Pictures asked for then, while
            // nothing could come, used to stay "coming" until restarted.
            let mut client = None;
            for _ in 0..60 {
                client = c.mgr.client(account).await;
                if client.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let Some(client) = client else {
                let mut st = c.st.lock().unwrap();
                for (k, _, shown) in &want {
                    if *shown {
                        st.emoji_checked.remove(k);
                        continue;
                    }
                    if matches!(st.sticker_pics.get(k), Some(None)) {
                        st.sticker_pics.remove(k);
                        st.sticker_failed_at.insert(k.clone(), Instant::now());
                    }
                }
                return;
            };
            for (k, x, shown) in want {
                let Ok(src) = x.source() else { continue };
                // An emoji already shown from the vault: is its file still on
                // the server (not a copy kept on this device)?
                if shown {
                    let req = matrix_sdk::media::MediaRequestParameters { source: src, format: matrix_sdk::media::MediaFormat::File };
                    if let Err(e) = client.media().get_media_content(&req, false).await {
                        let e = format!("{e:#}");
                        if e.contains("404") || e.contains("NOT_FOUND") || e.contains("not found") {
                            tracing::info!("the file of :{}: is gone from the server; uploading it again", x.name);
                            c.reupload_emoji(&x.name).await;
                        } else {
                            c.st.lock().unwrap().emoji_checked.remove(&k);
                        }
                    }
                    continue;
                }
                // Tried a few times: a server not answering yet (just back
                // online) or busy for a moment.
                let mut px = None;
                for wait in [0, 3, 10] {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    match timeline::download(&client, &src, None).await {
                        Ok(b) => {
                            // Kept in the vault from now on.
                            if b.len() <= stickers::MAX_KEPT_FILE
                                && let Some(v) = &from
                                && let Err(e) = c.mgr.set_extra(v, &stickers::file_key(&k), &stickers::pack(&b)).await
                            {
                                tracing::info!("couldn't keep the file of :{}: in the vault ({e:#})", x.name);
                            }
                            px = tokio::task::spawn_blocking(move || decode(&b, 96, 96, false)).await.ok().flatten();
                            break;
                        }
                        Err(e) => tracing::info!("couldn't fetch the picture of :{}: ({e:#})", x.name),
                    }
                }
                let mut st = c.st.lock().unwrap();
                // Not one from a vault switched away from meanwhile.
                if st.sticker_vault != from {
                    return;
                }
                match px {
                    Some(p) => {
                        st.sticker_pics.insert(k.clone(), Some(p));
                        st.sticker_failed_at.remove(&k);
                    }
                    // Not marked as coming: asked for again when next shown,
                    // a minute on.
                    None => {
                        st.sticker_pics.remove(&k);
                        st.sticker_failed_at.insert(k, Instant::now());
                    }
                }
            }
            c.show_stickers();
            c.show_quick_reactions();
        });
    }

    /// The vault to keep your own additions in: the open account's, else
    /// the last one unlocked.
    async fn spell_vault(&self) -> Option<VaultId> {
        let v = match self.current() {
            Some(key) => self.vault_of(key.0).await,
            None => None,
        };
        v.or_else(|| self.st.lock().unwrap().active_vault.clone())
    }

    async fn cancel_reply(&self) {
        self.st.lock().unwrap().reply_to = None;
    }

    /// Takes a waiting file off the list.
    fn remove_pending_file(&self, index: i32) {
        {
            let mut st = self.st.lock().unwrap();
            if let Ok(i) = usize::try_from(index)
                && i < st.pending_files.len()
            {
                release_pending(vec![st.pending_files.remove(i)]);
            }
        }
        self.show_pending_files();
    }

    fn show_pending_files(&self) {
        let names: Vec<SharedString> = self
            .st
            .lock()
            .unwrap()
            .pending_files
            .iter()
            .map(|p| {
                s(p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default())
            })
            .collect();
        self.ui(move |u| u.set_pending_files(ModelRc::new(VecModel::from(names))));
    }

    /// Uploads `paths` (a few at once) and posts them in order: the first as
    /// a reply to `reply_to`, the last with `caption` under it.
    async fn send_files(
        &self,
        room: matrix_sdk::Room,
        paths: Vec<PathBuf>,
        caption: String,
        reply_to: Option<OwnedEventId>,
        hidden: bool,
    ) {
        let opts = self.settings.lock().unwrap().upload.clone();
        let ticket = self.uploads_start();
        // Uploads at once are limited by size as well as number: each file
        // is held in memory a few times over while it's prepared, encrypted
        // and sent, so several big videos at once can run out of memory.
        let slots = Arc::new(tokio::sync::Semaphore::new(UPLOADS_AT_ONCE));
        let room_for = Arc::new(tokio::sync::Semaphore::new(UPLOAD_MB_AT_ONCE as usize));
        let shown = Arc::new(Mutex::new(Uploads {
            total: paths.len(),
            ..Default::default()
        }));
        let count = paths.len();
        let mut jobs = Vec::new();
        for (i, path) in paths.into_iter().enumerate() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (me, room, opts, slots, shown, room_for) = (
                self.clone(),
                room.clone(),
                opts.clone(),
                slots.clone(),
                shown.clone(),
                room_for.clone(),
            );
            jobs.push((
                name.clone(),
                tokio::spawn(async move {
                    // Its size in MB (a file bigger than the whole allowance goes alone).
                    let mb = std::fs::metadata(&path).map_or(1, |m| (m.len() / 1_048_576).max(1)).min(UPLOAD_MB_AT_ONCE) as u32;
                    let _room = room_for.acquire_many_owned(mb).await;
                    let _slot = slots.acquire_owned().await;
                    let progress = {
                        let (me, shown) = (me.clone(), shown.clone());
                        move |pct: u8| {
                            let line = {
                                let mut u = shown.lock().unwrap();
                                u.active.insert(i, (name.clone(), pct));
                                u.line()
                            };
                            me.status(line);
                        }
                    };
                    progress(0);
                    let r = me.stoppable(ticket, timeline::upload_file(&room, &path, &opts, progress)).await;
                    shown.lock().unwrap().active.remove(&i);
                    r
                }),
            ));
        }
        let mut failed = Vec::new();
        let mut stopped = 0;
        for (i, (name, job)) in jobs.into_iter().enumerate() {
            let reply = if i == 0 { reply_to.as_deref() } else { None };
            let r = match job.await {
                Ok(Err(e)) if e.to_string() == "cancelled" => {
                    stopped += 1;
                    continue;
                }
                // Hidden: an event other apps don't show, carrying the file.
                Ok(Ok(message)) if hidden => {
                    let caption = if i + 1 == count { caption.as_str() } else { "" };
                    timeline::send_hidden(&room, caption, Some(message), None).await.map(drop)
                }
                Ok(Ok(message)) => {
                    let message = if i + 1 == count {
                        whisker_core::upload::with_caption(message, &caption)
                    } else {
                        message
                    };
                    whisker_core::upload::post_reply(&room, message, reply)
                        .await
                        .map(drop)
                }
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            };
            let line = {
                let mut u = shown.lock().unwrap();
                u.done += 1;
                u.line()
            };
            match r {
                Ok(()) => self.status(line),
                Err(e) => failed.push(format!("{name}: {e:#}")),
            }
        }
        self.uploads_end();
        if stopped > 0 {
            failed.push(format!("{stopped} not sent (stopped)"));
        }
        match failed.as_slice() {
            [] => self.status(""),
            [one] => self.status(format!("Couldn't send {one}")),
            many => self.status(format!(
                "Couldn't send {} files. {}",
                many.len(),
                many.join("; ")
            )),
        }
        // The caption isn't lost when the file carrying it failed.
        if !failed.is_empty() && !caption.is_empty() {
            self.ui(move |u| {
                if u.get_draft().is_empty() {
                    u.set_draft(s(caption));
                }
            });
        }
    }

    fn find(&self, key: &RoomKey, id: &str) -> Option<HistoryItem> {
        let st = self.st.lock().unwrap();
        let in_chat = st.messages.get(key).and_then(|l| l.iter().find(|m| m.event_id.as_str() == id));
        // Or a file from the room panel's list, sent long before what's loaded.
        let in_files = || st.files.as_ref().filter(|f| &f.key == key).and_then(|f| f.items.iter().find(|m| m.event_id.as_str() == id));
        in_chat.or_else(in_files).cloned()
    }

    /// A link clicked anywhere: a person's opens their profile, a room's
    /// opens it (or a preview), anything else is a web link.
    async fn open_any_link(&self, l: String) {
        match room_link(&l) {
            Some(RoomLink::User(user)) => self.profile_requested(user).await,
            Some(RoomLink::Room(target, via)) => self.open_preview(target, via).await,
            None => self.open_web_link(l).await,
        }
    }

    /// A person named in message `m` was clicked (or tapped): a reply to the
    /// message, with them mentioned in it, as to greet them.
    async fn greet(&self, m: &HistoryItem, user: OwnedUserId) {
        let name = ui::people(m).into_iter().find(|(_, u)| u == user.as_str()).map_or_else(|| user.to_string(), |(n, _)| n);
        let label = format!("{}: {}", ui::short_name(m.sender_label()), m.body.lines().next().unwrap_or_default());
        let id = m.event_id.to_string();
        // What's in the box now: the copy kept here can be stale (a sent
        // message's text stayed in it, and came back with the name).
        let typed = self.read(|u| u.get_draft().to_string()).await.unwrap_or_default();
        let new = {
            let mut st = self.st.lock().unwrap();
            st.reply_to = Some(m.event_id.clone());
            let mut new = typed;
            if !new.is_empty() && !new.ends_with(char::is_whitespace) {
                new.push(' ');
            }
            new.push_str(&name);
            new.push(' ');
            st.mentions.push((name, user));
            st.draft = new.clone();
            new
        };
        self.ui(move |u| {
            u.set_editing(s(""));
            u.set_reply_label(s(label));
            u.set_reply_to(s(&id));
            u.set_draft(s(&new));
            u.set_cursor_at(new.len() as i32);
            u.set_cursor_request(u.get_cursor_request() + 1);
        });
    }

    async fn message_action(&self, action: String, id: String) {
        // A link in a message's text. A person named there: a reply to them
        // (their profile is in the message's menu). Anything else opens.
        if let Some(l) = action.strip_prefix("link|") {
            let found = match self.current_room().await {
                Some((key, _)) => self.find(&key, &id),
                None => None,
            };
            match (room_link(l), found) {
                (Some(RoomLink::User(user)), Some(m)) if !m.notice => match OwnedUserId::try_from(user) {
                    Ok(u) => self.greet(&m, u).await,
                    Err(_) => {}
                },
                _ => self.open_any_link(l.to_owned()).await,
            }
            return;
        }
        let Some((key, room)) = self.current_room().await else { return };
        let Some(m) = self.find(&key, &id) else { return };
        match action.as_str() {
            // Clicking a name replies, but not when that "click" ended a drag selection.
            #[cfg(not(target_os = "android"))]
            "reply" if select::take_just_dragged() => {}
            "jump" => {
                if let Some(target) = m.reply_to.clone() {
                    self.jump_to(&key, &room, target).await;
                }
            }
            "reply" => {
                self.st.lock().unwrap().reply_to = Some(m.event_id.clone());
                let label = format!("{}: {}", ui::short_name(m.sender_label()), m.body.lines().next().unwrap_or_default());
                self.ui(move |u| {
                    u.set_editing(s(""));
                    u.set_reply_label(s(label));
                    u.set_reply_to(s(&id));
                });
            }
            "quote" => {
                let quoted: String = m.body.lines().map(|l| format!("> {l}\n")).collect();
                self.ui(move |u| {
                    let draft = format!("{quoted}\n{}", u.get_draft());
                    // Ready to type the answer under the quote.
                    u.set_cursor_at((quoted.len() + 1) as i32);
                    u.set_draft(s(draft));
                    u.set_cursor_request(u.get_cursor_request() + 1);
                });
            }
            // Developer mode: everything a room event changed.
            "changes" => {
                let text = m.details.join("\n");
                self.ui(move |u| {
                    u.set_select_title(s("What changed"));
                    u.set_select_text(s(text));
                });
            }
            "source" => {
                let text = match room.event(&m.event_id, None).await {
                    Ok(ev) => {
                        let pretty = |j: &str| serde_json::from_str::<serde_json::Value>(j).and_then(|v| serde_json::to_string_pretty(&v)).unwrap_or_else(|_| j.to_owned());
                        let shown = pretty(ev.raw().json().get());
                        match ev.encryption_info() {
                            Some(info) => format!("{shown}\n\n// Decrypted. Sent from session {}.", info.sender_device.as_deref().map(|d| d.as_str()).unwrap_or("unknown")),
                            None => shown,
                        }
                    }
                    Err(e) => format!("Couldn't fetch the source: {e}"),
                };
                self.ui(move |u| {
                    u.set_select_title(s("Message source"));
                    u.set_select_text(s(text));
                });
            }
            "edit" => {
                self.st.lock().unwrap().editing = Some(m.event_id.clone());
                // A file's text is its caption, or a stand-in when it has none.
                let body = if m.media.is_some() && !timeline::is_caption(&m.body) { String::new() } else { m.body.clone() };
                self.ui(move |u| {
                    u.set_reply_to(s(""));
                    u.set_editing(s(&id));
                    u.set_draft(s(body));
                });
            }
            "delete" => {
                // Our own message's files, read before deleting empties it,
                // so the server can delete them too (anoncat).
                let files = if m.sender == room.own_user_id() { whisker_core::anoncat::own_files(&room, &m.event_id).await } else { Vec::new() };
                match room.redact(&m.event_id, None, None).await {
                Ok(_) => {
                    self.delete_files(&room, files);
                    let n = {
                        let mut st = self.st.lock().unwrap();
                        st.checked.remove(&m.event_id);
                        st.checked.len()
                    };
                    self.ui(move |u| u.set_checked_count(n as i32));
                    self.remove_message(&key, &m.event_id)
                }
                Err(e) => self.status(format!("Couldn't delete: {e}")),
                }
            }
            "bookmark" => self.toggle_bookmark(&key, &m).await,
            // The small box on a message: ticked or not.
            "check" => {
                let n = {
                    let mut st = self.st.lock().unwrap();
                    if !st.checked.remove(&m.event_id) {
                        st.checked.insert(m.event_id.clone());
                    }
                    st.checked.len()
                };
                self.ui(move |u| u.set_checked_count(n as i32));
                self.update_message(&key, &m.event_id);
            }
            "uncheck-all" => {
                let was: Vec<OwnedEventId> = self.st.lock().unwrap().checked.drain().collect();
                self.ui(|u| u.set_checked_count(0));
                for id in &was {
                    self.update_message(&key, id);
                }
            }
            // Everything ticked, deleted one after another; the chat stays
            // where it is.
            "delete-checked" => {
                let ids: Vec<OwnedEventId> = self.st.lock().unwrap().checked.iter().cloned().collect();
                // Others' messages (ticked to save their pictures) only
                // where this account may delete them.
                let others_ok = self.read(|u| u.get_can_delete_others()).await.unwrap_or(false);
                let me = room.own_user_id().to_owned();
                let (ids, kept): (Vec<OwnedEventId>, Vec<OwnedEventId>) = ids.into_iter().partition(|id| others_ok || self.find(&key, id.as_str()).is_some_and(|m| m.sender == me));
                if ids.is_empty() {
                    return self.status("None of the checked messages are yours to delete.");
                }
                let total = ids.len();
                self.status(format!("Deleting {total} messages…"));
                let mut gone = Vec::new();
                let mut failed = None;
                for id in ids {
                    let files = if self.find(&key, id.as_str()).is_some_and(|m| m.sender == me) { whisker_core::anoncat::own_files(&room, &id).await } else { Vec::new() };
                    match room.redact(&id, None, None).await {
                        Ok(_) => {
                            self.delete_files(&room, files);
                            gone.push(id)
                        }
                        Err(e) => failed = Some(e.to_string()),
                    }
                }
                let n = {
                    let mut st = self.st.lock().unwrap();
                    for id in &gone {
                        st.checked.remove(id);
                    }
                    st.checked.len()
                };
                self.ui(move |u| u.set_checked_count(n as i32));
                self.forget_deleted(&key, &gone);
                self.schedule_rooms();
                if self.current().as_ref() == Some(&key) {
                    self.show_messages().await;
                    self.show_thread().await;
                }
                match failed {
                    Some(e) => self.status(format!("Deleted {} of {total}; the rest couldn't be ({e}) and are still ticked", gone.len())),
                    None if kept.is_empty() => self.status(format!("Deleted {total} messages")),
                    None => self.status(format!("Deleted {total} messages; {} checked aren't yours, so they're left (and still ticked)", kept.len())),
                }
            }
            "kick" | "ban" => {
                let a = if action == "kick" {
                    ModAction::Kick { user: m.sender.clone(), reason: None }
                } else {
                    ModAction::Ban { user: m.sender.clone(), reason: None }
                };
                match a.apply(&room).await {
                    Ok(()) => self.status(format!("Done: {a}")),
                    Err(e) => self.status(format!("Failed: {e}")),
                }
            }
            "retry-media" if self.st.lock().unwrap().picture_unreadable.contains(&m.event_id) => self.view_image(&key, m).await,
            "retry-media" => self.retry_picture(&key, m),
            "link-preview" => {
                let url = {
                    let mut st = self.st.lock().unwrap();
                    st.link_cards.get_mut(&m.event_id).filter(|c| c.state == ui::CardState::Offer).map(|c| {
                        c.state = ui::CardState::Loading;
                        c.url.clone()
                    })
                };
                if let Some(url) = url {
                    self.update_message(&key, &m.event_id);
                    self.load_link_card(&key, m.event_id.clone(), url);
                }
            }
            "copy-file" => {
                let Some(media) = &m.media else { return };
                let (link, keyed) = files::link_for(&media.source, &room, &m.event_id);
                self.ui(move |u| u.invoke_copy_text(s(link)));
                if keyed {
                    self.status("Copied. The file is encrypted, so the link works for people in this room.");
                }
            }
            // Whisker's own notes (where history starts) are nobody's.
            "profile" if m.notice && m.event_id.as_str().starts_with("$whisker-") => {}
            // A join, leave, kick…: the person it's about, not who did it.
            // A pin change: the message it's about.
            "profile" if m.notice && m.reply_to.is_some() => {
                if let Some(target) = m.reply_to.clone() {
                    self.jump_to(&key, &room, target).await;
                }
            }
            "profile" => self.open_profile(&key, m.member.as_ref().map_or_else(|| m.sender.clone(), |c| c.user.clone())).await,
            // Block (Matrix's ignore): from the message menu, when turned on.
            "block" if !m.notice && !m.sender.as_str().is_empty() => {
                self.profile_action("ignore".into(), m.sender.to_string()).await;
                self.load_blocked().await;
            }
            "save" => self.save_media(&key, m, false).await,
            "save-checked" => self.save_checked(&key).await,
            "share-checked" => self.share_checked(&key).await,
            "share" => self.save_media(&key, m, true).await,
            a @ ("save-sticker" | "save-emoji") => {
                let Some(media) = m.media.clone() else { return };
                let as_emoji = a == "save-emoji";
                let stem = media.name.rsplit_once('.').map_or(media.name.as_str(), |(a, _)| a).to_owned();
                let suggested = stickers::clean_name(&stem).unwrap_or_default();
                // Custom emoji are plain files (that's how every app reads
                // them): an encrypted picture needs a plain copy.
                let note = if as_emoji && matches!(media.source, MediaSource::Encrypted(_)) {
                    "This picture is encrypted. Custom emoji have to be plain files, so saving it uploads an unencrypted copy (without its metadata) that your server can see."
                } else {
                    ""
                };
                {
                    let mut st = self.st.lock().unwrap();
                    st.sticker_from = Some(media);
                    st.sticker_as_emoji = as_emoji;
                }
                self.ui(move |u| {
                    u.set_sticker_name(s(suggested));
                    u.set_sticker_error(s(""));
                    u.set_sticker_as_emoji(as_emoji);
                    u.set_sticker_note(s(note));
                    u.set_sticker_save_open(true);
                });
            }
            "play" if m.media.is_none() => self.play_youtube(&key, m).await,
            "play" => {
                PLAY_BIG.store(false, std::sync::atomic::Ordering::Relaxed);
                self.play_media(&key, m).await
            }
            "play-big" => {
                PLAY_BIG.store(true, std::sync::atomic::Ordering::Relaxed);
                self.play_media(&key, m).await
            }
            "view" => self.view_image(&key, m).await,
            // From the room panel's file list: the message it came in.
            // From the room's files: the list stays open when the message
            // is too far back to load.
            "show-in-chat" => {
                if self.scroll_to(&key, &m.event_id).await || self.go_back_to(&key, &room, &m).await {
                    let id = m.event_id.to_string();
                    // The panel goes first. On a phone the chat isn't drawn
                    // while it's open: rows made with the message already
                    // marked never scrolled to it (nothing changed for
                    // them), so it stayed wherever the chat was. Marked a
                    // moment later, once the chat is back, it's scrolled to.
                    self.ui(|u| {
                        u.set_room_info_open(false);
                        u.set_jump_id(s(""));
                    });
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    self.ui(move |u| u.set_jump_id(s(id)));
                } else {
                    self.status("That's further back than Whisker loads at once. Play, save or forward it from here.");
                }
            }
            // From the room's files: played big, as there's no message on
            // screen to play it in; anything else is saved.
            "open-file" => match m.media.as_ref().map(|md| &md.kind) {
                Some(MediaKind::Video | MediaKind::Audio) => {
                    PLAY_BIG.store(true, std::sync::atomic::Ordering::Relaxed);
                    // Already playing in its message: made big.
                    #[cfg(any(target_os = "linux", target_os = "android", windows))]
                    if player::is_loaded(m.event_id.as_str()) {
                        return player::set_large(&self.ui, true);
                    }
                    self.play_media(&key, m).await;
                }
                Some(MediaKind::Image) => self.view_image(&key, m).await,
                // Whisker can't show it: on Android, which app to open it
                // with (or Save, unencrypted) is asked, never saved at once.
                #[cfg(target_os = "android")]
                _ => self.offer_file(&key, m, file_apps::How::View).await,
                #[cfg(not(target_os = "android"))]
                _ => self.save_media(&key, m, false).await,
            },
            "forward" => self.open_forward(key, m.event_id).await,
            "thread" => self.open_thread(m.thread.clone().unwrap_or(m.event_id)).await,
            a if a.starts_with("react:") => self.toggle_reaction(&key, &room, &m.event_id, &a[6..]).await,
            a if a.starts_with("vote:") => self.vote(&key, &room, m, &a[5..]).await,
            "end-poll" => {
                if let Err(e) = whisker_core::polls::end(&room, &m.event_id).await {
                    self.status(format!("Couldn't end the poll: {e:#}"));
                }
            }
            _ => {}
        }
    }

    /// Picks `answer` in a poll (or takes it back if it was picked). With
    /// one answer allowed, picking another replaces it; with more, it's
    /// added (while there's room).
    async fn vote(&self, key: &RoomKey, room: &matrix_sdk::Room, m: HistoryItem, answer: &str) {
        let Some(poll) = &m.poll else { return };
        let me = room.own_user_id().to_owned();
        let (picked, ended) = {
            let st = self.st.lock().unwrap();
            let votes: Vec<&whisker_core::polls::Vote> = st.votes.get(key).map(|l| l.iter().filter(|v| v.poll == m.event_id).collect()).unwrap_or_default();
            let t = whisker_core::polls::tally(poll, &m.sender, &votes, Some(&me));
            let picked: Vec<String> = poll.answers.iter().zip(&t.mine).filter(|(_, mine)| **mine).map(|((id, _), _)| id.clone()).collect();
            (picked, t.ended)
        };
        if ended {
            return self.status("This poll has ended.");
        }
        let mut now = picked.clone();
        if now.iter().any(|a| a == answer) {
            now.retain(|a| a != answer);
        } else if poll.max_selections == 1 {
            now = vec![answer.to_owned()];
        } else if now.len() < poll.max_selections {
            now.push(answer.to_owned());
        } else {
            return self.status(format!("You can pick at most {} answers: take one back first.", poll.max_selections));
        }
        // Shown at once; the server's copy replaces it.
        let local = whisker_core::polls::Vote {
            event_id: OwnedEventId::try_from(format!("{}vote-{}", timeline::LOCAL_ECHO, whisker_core::vault::random_secret())).unwrap_or_else(|_| m.event_id.clone()),
            poll: m.event_id.clone(),
            sender: me,
            ts: MilliSecondsSinceUnixEpoch::now(),
            answers: now.clone(),
            end: false,
        };
        let local_id = local.event_id.clone();
        self.merge_votes(key, vec![local]);
        self.update_message(key, &m.event_id);
        let res = whisker_core::polls::vote(room, &m.event_id, &now).await;
        {
            let mut st = self.st.lock().unwrap();
            if let Some(list) = st.votes.get_mut(key) {
                list.retain(|v| v.event_id != local_id);
            }
        }
        match res {
            Ok(id) => {
                let vote = whisker_core::polls::Vote { event_id: id, poll: m.event_id.clone(), sender: room.own_user_id().to_owned(), ts: MilliSecondsSinceUnixEpoch::now(), answers: now, end: false };
                self.merge_votes(key, vec![vote]);
            }
            Err(e) => self.status(format!("Couldn't vote: {e:#}")),
        }
        self.update_message(key, &m.event_id);
    }

    /// Adds our `emoji` reaction to a message, or takes it back if it's there.
    async fn toggle_reaction(&self, key: &RoomKey, room: &matrix_sdk::Room, target: &OwnedEventId, emoji: &str) {
        let me = room.own_user_id().to_owned();
        let ours = self.st.lock().unwrap().reactions.get(key).and_then(|l| l.iter().find(|r| &r.target == target && r.key == emoji && r.sender == me).map(|r| r.event_id.clone()));
        match ours {
            Some(id) => {
                if let Some(l) = self.st.lock().unwrap().reactions.get_mut(key) {
                    l.retain(|r| r.event_id != id);
                }
                self.update_message(key, target);
                if !id.as_str().starts_with(timeline::LOCAL_ECHO) {
                    match room.redact(&id, None, None).await {
                        Err(e) => self.status(format!("Couldn't remove the reaction: {e}")),
                        // Your own custom emoji: anoncat deletes its file with
                        // the reaction, so it's uploaded again from the vault.
                        Ok(_) if whisker_core::anoncat::is_kept(emoji) && whisker_core::anoncat::deletes_files(&room.client()) => {
                            let name = self.st.lock().unwrap().emoji.iter().find(|(_, x)| x.mxc().is_some_and(|m| m.as_str() == emoji)).map(|(_, x)| x.name.clone());
                            if let Some(name) = name {
                                let c = self.clone();
                                self.spawn(async move {
                                    // After the server's deleted it.
                                    tokio::time::sleep(Duration::from_secs(3)).await;
                                    c.reupload_emoji(&name).await;
                                });
                            }
                        }
                        Ok(_) => {}
                    }
                }
            }
            None => {
                // Show it straight away; swap in the real id once sent.
                let Ok(local) = OwnedEventId::try_from(format!("{}{}", timeline::LOCAL_ECHO, &whisker_core::vault::random_secret()[..12])) else { return };
                let r = timeline::Reaction { event_id: local, target: target.clone(), key: emoji.to_owned(), sender: me };
                self.merge_reactions(key, vec![r.clone()]);
                self.update_message(key, target);
                let sent = timeline::react(room, target, emoji).await;
                let mut st = self.st.lock().unwrap();
                let list = st.reactions.entry(key.clone()).or_default();
                match sent {
                    Ok(id) => {
                        if list.iter().any(|x| x.event_id == id) {
                            list.retain(|x| x.event_id != r.event_id);
                        } else if let Some(x) = list.iter_mut().find(|x| x.event_id == r.event_id) {
                            x.event_id = id;
                        }
                    }
                    Err(e) => {
                        list.retain(|x| x.event_id != r.event_id);
                        drop(st);
                        self.status(format!("Couldn't react: {e:#}"));
                    }
                }
                self.update_message(key, target);
            }
        }
    }

    /// Opens "Forward to…" for a message, listing the account's rooms.
    async fn open_forward(&self, key: RoomKey, event_id: OwnedEventId) {
        let account = key.0;
        {
            let mut st = self.st.lock().unwrap();
            st.forwarding = Some((key, event_id));
            st.forward_account = Some(account);
        }
        let accounts = self.mgr.accounts().await;
        for a in &accounts {
            if let Some(m) = &a.avatar {
                self.fetch_avatars(a.id, [m.clone()]);
            }
        }
        let px = self.avatars.clone();
        self.ui(move |u| {
            u.set_forward_accounts(ModelRc::new(VecModel::from(account_items(&accounts, &px))));
            u.set_forward_account(s(account.to_string()));
            u.set_forward_query(s(""));
            u.set_forward_status(s(""));
            u.set_forward_open(true);
        });
        self.forward_search(String::new()).await;
    }

    /// Forwarding from another of the signed-in accounts.
    async fn forward_pick_account(&self, id: String) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        self.st.lock().unwrap().forward_account = Some(id);
        self.ui(move |u| {
            u.set_forward_account(s(id.to_string()));
            u.set_forward_query(s(""));
            u.set_forward_status(s(""));
        });
        self.forward_search(String::new()).await;
    }

    async fn forward_search(&self, q: String) {
        let Some(account) = self.st.lock().unwrap().forward_account else { return };
        self.room_choices(account, q).await;
    }
}

/// Accounts as rows for picking one (UI thread only).
fn account_items(accounts: &[AccountSummary], px: &ui::PixelCache) -> Vec<AccountItem> {
    ui::with(|m| {
        accounts
            .iter()
            .map(|a| {
                let (initial, hue) = initial_hue(&a.display_name);
                AccountItem {
                    id: s(a.id.to_string()),
                    name: s(&a.display_name),
                    user_id: s(&a.user_id),
                    tags: s(""),
                    is_agent: a.kind == AccountKind::Agent,
                    initial,
                    hue,
                    avatar: m.avatar(&a.avatar, px),
                    unread: 0,
                }
            })
            .collect()
    })
    .unwrap_or_default()
}

impl Ctl {
    /// Fills the room list the Forward and Share dialogs pick from: the
    /// account's rooms whose name has `q`. Returns how many there are.
    async fn room_choices(&self, account: AccountId, q: String) -> usize {
        let q = q.to_lowercase();
        let rooms: Vec<_> = self.mgr.rooms(account).await.into_iter().filter(|r| !r.invite && !r.is_space && (q.is_empty() || r.name.to_lowercase().contains(&q))).collect();
        let n = rooms.len();
        self.fetch_avatars(account, rooms.iter().filter_map(|r| r.avatar.clone()));
        let px = self.avatars.clone();
        self.ui(move |_| {
            ui::with(|m| {
                let items: Vec<ForwardItem> = rooms
                    .iter()
                    .map(|r| {
                        let (initial, hue) = initial_hue(&r.name);
                        ForwardItem { id: s(r.room_id.as_str()), name: s(&r.name), initial, hue, avatar: m.avatar(&r.avatar, &px), sent: false }
                    })
                    .collect();
                m.forward.set_vec(items);
            });
        });
        n
    }

    async fn forward_to(&self, target: String) {
        let (Some(((account, from_id), event_id)), Some(sender)) = ({
            let st = self.st.lock().unwrap();
            (st.forwarding.clone(), st.forward_account)
        }) else {
            return;
        };
        let Some(client) = self.mgr.client(account).await else { return };
        // Sent by another account: the message is read with its own account
        // and sent with the other (a plain file's address travels in the
        // message; an encrypted file goes as a fresh copy with its own key).
        let Some(sending) = self.mgr.client(sender).await else { return };
        let (Some(from), Some(to)) = (client.get_room(&from_id), OwnedRoomId::try_from(target.as_str()).ok().and_then(|id| sending.get_room(&id))) else { return };
        // An edited text message goes as its newest text.
        let found = self.find(&(account, from_id.clone()), event_id.as_str());
        // An encrypted file goes as a fresh copy (downloaded, then uploaded
        // again with a key of its own), which takes a while for a big one:
        // say so, instead of a greyed button and nothing else.
        // Unless it's sent as it is (Settings): only by the account that has
        // it, so another account's copy never shares its address.
        let as_is = sender == account && self.settings.lock().unwrap().forward_as_is;
        if let Some(media) = found.as_ref().and_then(|m| m.media.as_ref()).filter(|m| !as_is && matches!(m.source, MediaSource::Encrypted(_))) {
            let size = media.size.map(|s| format!(" ({})", ui::human_size(s))).unwrap_or_default();
            self.ui(move |u| u.set_forward_status(s(format!("Copying the file{size}: it's downloaded, then uploaded again with a new key. This takes a while for a big file…"))));
        }
        let edited = found.filter(|m| m.edited && m.media.is_none()).map(|m| m.body);
        let mark = |sent: bool, id: String| {
            move |_: &AppWindow| {
                ui::with(|m| {
                    if let Some(i) = (0..m.forward.row_count()).find(|&i| m.forward.row_data(i).is_some_and(|r| r.id == id.as_str())) {
                        let mut r = m.forward.row_data(i).unwrap();
                        r.sent = sent;
                        m.forward.set_row_data(i, r);
                    }
                });
            }
        };
        self.ui(mark(true, target.clone()));
        let opts = self.settings.lock().unwrap().upload.clone();
        match timeline::forward(&from, &event_id, &to, edited.as_deref(), &opts, as_is).await {
            Ok(_) => {
                let name = timeline::room_name(&to).await;
                self.ui(move |u| u.set_forward_status(s(format!("Forwarded to {name}."))));
            }
            Err(e) => {
                let m = format!("Couldn't forward: {e:#}");
                self.ui(mark(false, target));
                self.ui(move |u| u.set_forward_status(s(m)));
            }
        }
    }

    // ---- spaces ----

    /// Fills the space page: the rooms the space lists, joined or not.
    async fn show_space(&self, key: &RoomKey, space: &matrix_sdk::Room) {
        let cached = self.st.lock().unwrap().space_rooms.get(key).filter(|(t, _)| t.elapsed() < Duration::from_secs(60)).map(|(_, l)| l.clone());
        let list = match cached {
            Some(l) => l,
            None => {
                self.ui(|u| {
                    u.set_space_loading(true);
                    u.set_space_rooms(ModelRc::default());
                });
                let l = timeline::space_rooms(space).await;
                self.st.lock().unwrap().space_rooms.insert(key.clone(), (Instant::now(), l.clone()));
                l
            }
        };
        if self.current().as_ref() != Some(key) {
            return;
        }
        self.fetch_avatars(key.0, list.iter().filter_map(|r| r.avatar.clone()));
        let client = space.client();
        let joined: Vec<bool> = list.iter().map(|r| client.get_room(&r.room_id).is_some_and(|x| x.state() == matrix_sdk::RoomState::Joined)).collect();
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<SpaceRoomItem> = ui::with(|m| {
                list.iter()
                    .zip(joined)
                    .map(|(r, joined)| {
                        let (initial, hue) = initial_hue(&r.name);
                        SpaceRoomItem {
                            id: s(r.room_id.as_str()),
                            name: s(&r.name),
                            topic: s(first_line(r.topic.as_deref().unwrap_or_default())),
                            members: s(if r.members == 1 {
                                "1 member".into()
                            } else {
                                format!("{} members", r.members)
                            }),
                            initial,
                            hue,
                            avatar: m.avatar(&r.avatar, &px),
                            joined,
                            space: r.is_space,
                            busy: false,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_space_rooms(ModelRc::new(VecModel::from(items)));
            u.set_space_loading(false);
        });
    }

    /// Joins a room listed on the open space's page, then opens it.
    async fn space_join(&self, id: String) {
        let Some((key, space)) = self.current_room().await else { return };
        let Some(r) = self.st.lock().unwrap().space_rooms.get(&key).and_then(|(_, l)| l.iter().find(|r| r.room_id.as_str() == id).cloned()) else { return };
        let busy = |on: bool, id: String| {
            move |u: &AppWindow| {
                let rows = u.get_space_rooms();
                if let Some(i) = (0..rows.row_count()).find(|&i| rows.row_data(i).is_some_and(|x| x.id == id.as_str())) {
                    let mut x = rows.row_data(i).unwrap();
                    x.busy = on;
                    rows.set_row_data(i, x);
                }
            }
        };
        self.ui(busy(true, id.clone()));
        match timeline::join_listed(&space.client(), &r).await {
            Ok(room) => {
                self.st.lock().unwrap().space_rooms.remove(&key);
                self.ui(move |u| {
                    u.set_current_room(s(room.room_id().as_str()));
                    u.set_stick_bottom(true);
                });
                self.select_room(id).await;
            }
            Err(e) => {
                let m = format!("Couldn't join {}: {e:#}", r.name);
                self.ui(busy(false, id));
                self.ui(move |u| u.set_space_status(s(m)));
            }
        }
    }

    // ---- sharing from other apps ----

    /// Takes files or text shared from another app (any thread). Opens the
    /// Share dialog, or waits for the vault to be unlocked.
    fn receive_share(&self, items: Vec<share::Shared>) {
        let c = self.clone();
        self.spawn(async move {
            c.ui(|u| {
                let _ = u.show();
            });
            if items.is_empty() {
                return;
            }
            let (what, unlocked) = {
                let mut st = c.st.lock().unwrap();
                st.sharing.extend(items);
                (share::summary(&st.sharing), st.active_vault.is_some())
            };
            c.ui(move |u| u.set_share_what(s(what)));
            if unlocked {
                c.open_share().await;
            }
        });
    }

    /// The Share dialog: which account sends it (skipped when there's only one).
    async fn open_share(&self) {
        let accounts = self.mgr.accounts().await;
        for a in &accounts {
            if let Some(m) = &a.avatar {
                self.fetch_avatars(a.id, [m.clone()]);
            }
        }
        let only = (accounts.len() == 1).then(|| accounts[0].id);
        let px = self.avatars.clone();
        self.ui(move |u| {
            let items: Vec<AccountItem> = ui::with(|m| {
                accounts
                    .iter()
                    .map(|a| {
                        let (initial, hue) = initial_hue(&a.display_name);
                        AccountItem {
                            id: s(a.id.to_string()),
                            name: s(&a.display_name),
                            user_id: s(&a.user_id),
                            tags: s(""),
                            is_agent: a.kind == AccountKind::Agent,
                            initial,
                            hue,
                            avatar: m.avatar(&a.avatar, &px),
                            unread: 0,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_share_accounts(ModelRc::new(VecModel::from(items)));
            u.set_share_step(0);
            u.set_share_query(s(""));
            u.set_share_status(s(""));
            u.set_share_busy(false);
            u.set_share_open(true);
        });
        if let Some(id) = only {
            self.share_pick_account(id.to_string()).await;
        }
    }

    async fn share_pick_account(&self, id: String) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        self.st.lock().unwrap().share_account = Some(id);
        let name = self.mgr.accounts().await.into_iter().find(|a| a.id == id).map(|a| a.display_name).unwrap_or_default();
        self.ui(move |u| {
            ui::with(|m| m.forward.set_vec(Vec::new()));
            u.set_share_account_name(s(name));
            u.set_share_query(s(""));
            u.set_share_step(1);
        });
        // Right after unlock the account may still be loading its rooms.
        for _ in 0..30 {
            if self.st.lock().unwrap().share_account != Some(id) || self.room_choices(id, String::new()).await > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn share_search(&self, q: String) {
        let Some(account) = self.st.lock().unwrap().share_account else { return };
        self.room_choices(account, q).await;
    }

    fn share_back(&self) {
        self.st.lock().unwrap().share_account = None;
        self.ui(|u| {
            ui::with(|m| m.forward.set_vec(Vec::new()));
            u.set_share_status(s(""));
            u.set_share_step(0);
        });
    }

    fn share_cancel(&self) {
        {
            let mut st = self.st.lock().unwrap();
            st.sharing.clear();
            st.share_account = None;
        }
        self.ui(|u| {
            u.set_share_open(false);
            u.set_share_what(s(""));
        });
    }

    /// Opens the room and sends everything shared to it in the background,
    /// the way files picked in a chat go: Whisker can be used meanwhile, the
    /// status line says how far it is, and its ✕ stops it.
    async fn share_to(&self, target: String) {
        let (Some(account), items) = ({
            let mut st = self.st.lock().unwrap();
            (st.share_account, std::mem::take(&mut st.sharing))
        }) else {
            return;
        };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = OwnedRoomId::try_from(target.as_str()).ok().and_then(|id| client.get_room(&id)) else {
            self.st.lock().unwrap().sharing = items;
            return;
        };
        {
            let mut st = self.st.lock().unwrap();
            st.share_account = None;
            st.account_chosen = true;
            st.account = Some(account);
            st.room = None;
        }
        self.sticker_vault_changed(false);
        let room_id = target.clone();
        self.ui(move |u| {
            u.set_share_busy(false);
            u.set_share_open(false);
            u.set_share_what(s(""));
            u.set_share_status(s(""));
            u.set_exploring(false);
            u.set_pane(2);
            u.set_current_room(s(&room_id));
        });
        let c = self.clone();
        self.spawn(async move {
            let ticket = c.uploads_start();
            let total = items.iter().filter(|i| !matches!(i, share::Shared::TooBig(_))).count();
            let mut too_big = Vec::new();
            let mut failed = Vec::new();
            let mut sent = 0;
            let mut stopped = false;
            for item in items {
                if c.upload_stopped(ticket) {
                    stopped = true;
                    break;
                }
                let r = match item {
                    share::Shared::File { name, data } => {
                        c.status(if total > 1 { format!("Sending {} of {total}: {name}…", sent + 1) } else { format!("Sending {name}…") });
                        let opts = c.settings.lock().unwrap().upload.clone();
                        c.stoppable(ticket, timeline::send_bytes(&room, &name, data, &opts)).await.map_err(|e| (name, e))
                    }
                    share::Shared::Text(t) => c.stoppable(ticket, async { timeline::send_text(&room, &t, None, &[]).await.map(drop) }).await.map_err(|e| ("the text".into(), e)),
                    share::Shared::TooBig(name) => {
                        too_big.push(name);
                        continue;
                    }
                };
                match r {
                    Ok(_) => sent += 1,
                    Err((_, e)) if e.to_string() == "cancelled" => {
                        stopped = true;
                        break;
                    }
                    Err((name, e)) => failed.push(format!("{name}: {e:#}")),
                }
            }
            c.uploads_end();
            let mut notes = Vec::new();
            if stopped {
                notes.push(format!("Stopped: sent {sent} of {total}."));
            }
            match failed.as_slice() {
                [] => {}
                [one] => notes.push(format!("Couldn't send {one}")),
                many => notes.push(format!("Couldn't send {} files. {}", many.len(), many.join("; "))),
            }
            if !too_big.is_empty() {
                notes.push(format!("Not sent (over 100 MB): {}", too_big.join(", ")));
            }
            c.status(notes.join(" "));
            c.refresh_accounts_only().await;
        });
        self.select_room(target).await;
        // More came in while the first lot was being chosen for.
        let more = !self.st.lock().unwrap().sharing.is_empty();
        if more {
            let what = share::summary(&self.st.lock().unwrap().sharing);
            self.ui(move |u| u.set_share_what(s(what)));
            self.open_share().await;
        }
    }

    /// The emoji picker's grid for `q`, eight to a row.
    fn emoji_search(&self, q: String) {
        let found = emoji::search(&q);
        self.ui(move |u| u.set_emoji_rows(emoji_rows(&found)));
    }

    /// Saves a message's file; with `share` (phones) it then goes to the
    /// Share menu, to send to another app.
    /// The open profile card's picture: shown full size, saved or shared.
    async fn profile_picture(&self, action: String) {
        let Some((key, user)) = self.st.lock().unwrap().profile_user.clone() else { return };
        let Some(client) = self.mgr.client(key.0).await else { return };
        let Some(room) = client.get_room(&key.1) else { return };
        let mxc = match timeline::member_profile(&room, &user).await.1 {
            Some(m) => Some(m),
            None => client.account().fetch_user_profile_of(&user).await.ok().and_then(|p| p.get_static::<matrix_sdk::ruma::profile::AvatarUrl>().ok().flatten()),
        };
        let Some(mxc) = mxc else { return self.status("They have no picture.") };
        let name = format!("{}-{}", user.localpart(), user.server_name()).replace(['/', '\\', ':'], "_");
        if action == "view" {
            let mut media = timeline::linked_media(mxc);
            media.kind = MediaKind::Image;
            media.name = name;
            media.linked = false;
            let item = HistoryItem {
                bot: false,
                event_id: OwnedEventId::try_from(format!("$whisker-avatar-{}", &whisker_core::vault::random_secret()[..12])).unwrap_or_else(|_| OwnedEventId::try_from("$whisker-avatar").expect("valid")),
                sender: user,
                sender_name: None,
                sender_avatar: None,
                body: String::new(),
                ts: MilliSecondsSinceUnixEpoch::now(),
                reply_to: None,
                media: Some(media),
                edited: false,
                notice: true,
                member: None,
                thread: None,
                pills: Vec::new(),
                shield: None,
                details: Vec::new(),
                dev_only: false,
                poll: None,
            };
            return self.view_image(&key, item).await;
        }
        self.status("Downloading…");
        let bytes = match timeline::download_in(&client, &key.1, &MediaSource::Plain(mxc), None).await {
            Ok(b) => b,
            Err(e) => return self.status(format!("Couldn't get the picture: {e:#}")),
        };
        // Its own kind decides the name's ending (the server doesn't say).
        let format = image::guess_format(&bytes).ok();
        let ext = format.and_then(|f| f.extensions_str().first().copied()).unwrap_or("png");
        let mime = format.map_or("image/png", |f| f.to_mime_type()).to_owned();
        // Shared from memory to an app picked from Whisker's own list; a
        // save is asked first, with sending it to an app offered instead.
        #[cfg(target_os = "android")]
        if action == "share" || action == "save" {
            let allowed = self.settings.lock().unwrap().share_apps.clone();
            let how = if action == "share" { file_apps::How::Share } else { file_apps::How::Save };
            return file_apps::offer(self.ui.clone(), allowed, format!("{name}.{ext}"), mime, bytes, how);
        }
        let Some(path) = save_file_as("Save picture", format!("{name}.{ext}")).await else {
            #[cfg(target_os = "android")]
            self.status("Couldn't save: Whisker's own folder can't be written to.");
            return;
        };
        if let Err(e) = tokio::fs::write(&path, bytes).await {
            return self.status(format!("Couldn't save: {e}"));
        }
        self.status(match finish_save(&path, &mime).await {
            Ok(shown) => format!("Saved to {shown}"),
            Err(e) if e == "Not saved" => "Not saved.".to_owned(),
            Err(e) => format!("Couldn't save: {e}"),
        });
    }

    /// Saves every ticked picture, video, sound and file: into a folder
    /// picked once (phones: the Download folder), under their own names
    /// (" (2)" added where one's taken). Ticked messages without a file are
    /// left out.
    async fn save_checked(&self, key: &RoomKey) {
        let ids: Vec<OwnedEventId> = self.st.lock().unwrap().checked.iter().cloned().collect();
        let mut items: Vec<HistoryItem> = ids.iter().filter_map(|id| self.find(key, id.as_str())).filter(|m| m.media.is_some()).collect();
        items.sort_by_key(|m| m.ts);
        if items.is_empty() {
            return self.status("None of the checked messages has a file to save.");
        }
        #[cfg(not(target_os = "android"))]
        let Some(folder) = tokio::task::spawn_blocking(|| rfd::FileDialog::new().set_title("Save checked files to").pick_folder()).await.ok().flatten() else { return };
        // Android's own screen asks for a folder: never one of Whisker's.
        #[cfg(target_os = "android")]
        let Some(folder) = tokio::task::spawn_blocking(droid::ask_folder).await.ok().flatten() else { return self.status("Not saved.") };
        #[cfg(target_os = "android")]
        let _release = {
            struct Release(String);
            impl Drop for Release {
                fn drop(&mut self) {
                    droid::release_place(&self.0);
                }
            }
            Release(folder.clone())
        };
        let Some(client) = self.mgr.client(key.0).await else { return };
        let total = items.len();
        let (mut saved, mut failed) = (0, None);
        for (i, m) in items.into_iter().enumerate() {
            let Some(media) = m.media else { continue };
            self.status(format!("Saving {} of {total}…", i + 1));
            let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
            let name = if name.trim().is_empty() { "file".to_owned() } else { name };
            #[cfg(not(target_os = "android"))]
            let path = {
                let (stem, ext) = match name.rsplit_once('.') {
                    Some((a, b)) if !a.is_empty() => (a.to_owned(), format!(".{b}")),
                    _ => (name.clone(), String::new()),
                };
                let mut path = folder.join(&name);
                let mut n = 2;
                while path.exists() {
                    path = folder.join(format!("{stem} ({n}){ext}"));
                    n += 1;
                }
                path
            };
            // Written to Whisker's own folder first, then into the one picked.
            #[cfg(target_os = "android")]
            let Some(path) = save_file_as("Save file", name).await else { continue };
            let r = self.cancellable(whisker_core::media_fetch::save_to(&client, key.1.clone(), &media.source, &path)).await;
            if let Err(e) = r {
                let mut part = path.clone().into_os_string();
                part.push(".part");
                let _ = tokio::fs::remove_file(&part).await;
                if e.to_string() == "cancelled" {
                    return self.status(format!("Saved {saved} of {total}; the rest was cancelled."));
                }
                failed = Some(format!("{e:#}"));
                continue;
            }
            let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
            #[cfg(not(target_os = "android"))]
            let done = finish_save(&path, &mime).await;
            #[cfg(target_os = "android")]
            let done = {
                let (folder, path2) = (folder.clone(), path.clone());
                let r = tokio::task::spawn_blocking(move || droid::publish_into(&folder, &path2, &mime)).await.unwrap_or_else(|e| Err(e.to_string()));
                if let Some(dir) = path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
                r
            };
            match done {
                Ok(_) => saved += 1,
                Err(e) => failed = Some(e),
            }
        }
        #[cfg(not(target_os = "android"))]
        let place = folder.display().to_string();
        #[cfg(target_os = "android")]
        let place = {
            let f = folder.clone();
            tokio::task::spawn_blocking(move || droid::place_name(&f)).await.ok().flatten().unwrap_or_else(|| "the folder you picked".to_owned())
        };
        match failed {
            Some(e) => self.status(format!("Saved {saved} of {total} to {place}; some couldn't be ({e})")),
            None => self.status(format!("Saved {saved} files to {place}")),
        }
    }

    /// Shares the files in the checked messages with an app, all at once
    /// (from memory: nothing is written to the phone on the way). Only
    /// phones share; elsewhere this saves them.
    async fn share_checked(&self, key: &RoomKey) {
        #[cfg(not(target_os = "android"))]
        return self.save_checked(key).await;
        #[cfg(target_os = "android")]
        {
            let ids: Vec<OwnedEventId> = self.st.lock().unwrap().checked.iter().cloned().collect();
            let mut items: Vec<HistoryItem> = ids.iter().filter_map(|id| self.find(key, id.as_str())).filter(|m| m.media.is_some()).collect();
            items.sort_by_key(|m| m.ts);
            if items.is_empty() {
                return self.status("None of the checked messages has a file to share.");
            }
            let Some(client) = self.mgr.client(key.0).await else { return };
            let total = items.len();
            let mut files = Vec::new();
            for (i, m) in items.into_iter().enumerate() {
                let Some(media) = m.media else { continue };
                self.status(format!("Getting {} of {total}…", i + 1));
                let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
                let name = if name.trim().is_empty() { "file".to_owned() } else { name };
                let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
                match self.cancellable(timeline::download_in(&client, &key.1, &media.source, None)).await {
                    Ok(bytes) => files.push((name, mime, bytes)),
                    Err(e) if e.to_string() == "cancelled" => return self.status("Cancelled."),
                    Err(e) => return self.status(format!("Couldn't get {name}: {e:#}")),
                }
            }
            let allowed = self.settings.lock().unwrap().share_apps.clone();
            file_apps::offer_many(self.ui.clone(), allowed, files);
        }
    }

    async fn save_media(&self, key: &RoomKey, m: HistoryItem, share: bool) {
        // Shared from memory to an app picked from Whisker's own list. A save
        // is asked first: the copy isn't encrypted, so sending it to an app
        // is offered instead.
        #[cfg(target_os = "android")]
        return self.offer_file(key, m, if share { file_apps::How::Share } else { file_apps::How::Save }).await;
        #[cfg(not(target_os = "android"))]
        {
            let Some(media) = m.media else { return };
            let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
            let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
            let Some(path) = save_file_as("Save file", name).await else { return };
            let Some(client) = self.mgr.client(key.0).await else { return };
            let progress = Arc::new(whisker_core::media_fetch::Progress::default());
            let watching = self.watch_progress(progress.clone(), |c, pct| c.status(format!("Downloading… {pct}%")));
            self.status("Downloading…");
            let r = self
                .cancellable(async {
                    // Straight to disk, a piece at a time: a file as big as the
                    // server takes, never all of it in memory.
                    whisker_core::media_fetch::with_progress(progress, whisker_core::media_fetch::save_to(&client, key.1.clone(), &media.source, &path)).await
                })
                .await;
            watching.abort();
            if let Err(e) = r {
                // Cancelled partway: what came is removed.
                let mut part = path.clone().into_os_string();
                part.push(".part");
                let _ = tokio::fs::remove_file(&part).await;
                return self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't save: {e:#}") });
            }
            let _ = share;
            self.status(match finish_save(&path, &mime).await {
                Ok(shown) => format!("Saved to {shown}"),
                Err(e) if e == "Not saved" => "Not saved.".to_owned(),
                Err(e) => format!("Couldn't save: {e}"),
            });
        }
    }

    /// Downloads a file into memory and offers the apps it can go to (see
    /// `file_apps`): to open it (Whisker can't show it), as a share, or
    /// to confirm a save. Nothing is written to the phone's storage unless
    /// Save is chosen there.
    #[cfg(target_os = "android")]
    async fn offer_file(&self, key: &RoomKey, m: HistoryItem, how: file_apps::How) {
        let Some(media) = m.media else { return };
        let name = timeline::plain_name(&media.name).replace(['/', '\\'], "_");
        let name = if name.trim().is_empty() { "file".to_owned() } else { name };
        let mime = media.mime.clone().filter(|m| m.contains('/')).unwrap_or_else(|| "application/octet-stream".to_owned());
        let Some(client) = self.mgr.client(key.0).await else { return };
        let progress = Arc::new(whisker_core::media_fetch::Progress::default());
        let watching = self.watch_progress(progress.clone(), |c, pct| c.status(format!("Downloading… {pct}%")));
        self.status("Downloading…");
        let r = self.cancellable(whisker_core::media_fetch::with_progress(progress, timeline::download_in(&client, &key.1, &media.source, None))).await;
        watching.abort();
        match r {
            Ok(bytes) => {
                let allowed = self.settings.lock().unwrap().share_apps.clone();
                file_apps::offer(self.ui.clone(), allowed, name, mime, bytes, how);
            }
            Err(e) => self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't get it: {e:#}") }),
        }
    }

    /// Plays a video or audio file: in the window where Whisker can (videos
    /// on Linux, and videos and sound on Android), else in the system's
    /// player. The file goes to the RAM folder (wiped when you lock), not
    /// the disk.
    async fn play_media(&self, key: &RoomKey, m: HistoryItem) {
        let Some(media) = m.media else { return };
        // Already loaded (a sound playing, say): pause or carry on.
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        if player::is_loaded(m.event_id.as_str()) {
            return player::toggle(&self.ui);
        }
        self.play_media_here(key, m.event_id.clone(), media).await;
    }

    async fn play_media_here(&self, key: &RoomKey, event_id: OwnedEventId, media: timeline::Media) {
        let Some(client) = self.mgr.client(key.0).await else { return };
        // Played in the window: videos, and sound (voice messages) too.
        let in_window = matches!(media.kind, MediaKind::Video | MediaKind::Audio);
        *LENGTH_HINT.lock().unwrap() = media.duration.map(|d| (event_id.to_string(), d.as_secs_f64()));
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        let _ = in_window;
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        if in_window && player::available() {
            player::stop(&self.ui);
            let id = event_id.to_string();
            self.ui(move |u| {
                let p = u.global::<Player>();
                p.set_id(s(id));
                p.set_loading(true);
                // From the files: big while it loads too.
                p.set_large(PLAY_BIG.load(std::sync::atomic::Ordering::Relaxed));
            });
            // Played while it streams when the server sends parts of
            // files, so it starts at once; else downloaded first, below.
            // A big file from another server: this account's server fetches
            // all of it before it answers, which can take minutes.
            let waiting = {
                let c = self.clone();
                self.rt.spawn(async move {
                    tokio::time::sleep(Duration::from_secs(8)).await;
                    c.status("Waiting for your server: it may be fetching the file from another server first (✕ to stop)…");
                })
            };
            // On disk, not in the RAM folder: a server that only sends whole
            // files has all of a video kept here while it plays (never
            // readable: see `RemoteFile::open_to_play`).
            let keep_in = self.mgr.data_dir().join("playing");
            let opened = self.cancellable(files::RemoteFile::open_to_play(&client, &media.source, Some(keep_in.as_path()))).await;
            waiting.abort();
            // What the server says the size is, else what the message says.
            let size = opened.as_ref().ok().and_then(|f| f.size()).or(media.size);
            match opened {
                Ok(file) if file.seekable() => {
                    if timeline::sniff_media(file.head()).is_none() {
                        self.ui(|u| u.global::<Player>().set_loading(false));
                        self.status("Couldn't open it: it isn't a video or audio file Whisker knows (use Save to keep it)");
                        return;
                    }
                    if file.downloading().is_some() {
                        self.show_downloading(file.clone(), event_id.to_string());
                    }
                    if self.play_streaming(file, event_id.to_string()).await {
                        if media.kind == MediaKind::Audio {
                            self.status("Playing, muted: tap the speaker to turn the sound on.");
                        }
                        return;
                    }
                }
                Err(e) if e.to_string() == "cancelled" => {
                    self.ui(|u| u.global::<Player>().set_loading(false));
                    self.status("Download cancelled.");
                    return;
                }
                Err(e) => tracing::info!("can't stream it, downloading it first: {e:#}"),
                Ok(_) => tracing::info!("the server sends only whole files; downloading it first"),
            }
            // Downloading it first means all of it in memory: fine for a
            // clip, not for gigabytes (a phone runs out and closes other
            // apps, a VPN among them).
            if let Some(s) = size.filter(|s| *s > WHOLE_MAX) {
                self.ui(|u| u.global::<Player>().set_loading(false));
                self.status(format!("Can't play it here: it's {} and couldn't be played a part at a time. Use Save to keep it.", ui::human_size(s)));
                return;
            }
        }
        let progress = Arc::new(whisker_core::media_fetch::Progress::default());
        let watching = self.watch_progress(progress.clone(), |c, pct| {
            c.ui(move |u| u.global::<Player>().set_progress(pct));
        });
        let r = self.cancellable(async {
            let bytes = whisker_core::media_fetch::with_progress(progress, timeline::download_in(&client, &key.1, &media.source, None)).await?;
            // The name is the sender's (`holiday.exe`): the file is named
            // after what its bytes really are, and only audio and video play.
            let Some(ext) = timeline::sniff_media(&bytes) else {
                anyhow::bail!("it isn't a video or audio file Whisker knows (use Save to keep it)");
            };
            anyhow::Ok((bytes, ext))
        })
        .await;
        watching.abort();
        self.ui(|u| u.global::<Player>().set_progress(0));
        match r {
            Ok((bytes, ext)) => self.play_downloaded(event_id.to_string(), bytes, ext, in_window, media.kind).await,
            Err(e) => {
                #[cfg(any(target_os = "linux", target_os = "android", windows))]
                self.ui(|u| u.global::<Player>().set_loading(false));
                self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't open it: {e:#}") });
            }
        }
    }

    /// Plays a video or sound downloaded whole: in the message itself where
    /// Whisker can show it, else in another player. On Linux and Android
    /// it's kept in Whisker's private folder (in RAM, on Linux) to play. On
    /// Windows, where that folder is on the disk, it's never written out:
    /// ffmpeg reads it from memory, over a private address on this computer.
    async fn play_downloaded(&self, id: String, bytes: Vec<u8>, ext: &'static str, here: bool, kind: MediaKind) {
        #[cfg(windows)]
        {
            let _ = ext;
            if here && player::available()
                && let Ok(relay) = files::Relay::serve(files::RemoteFile::in_memory(bytes)).await
            {
                let ui = self.ui.clone();
                if tokio::task::spawn_blocking(move || player::play_stream(ui, id, relay)).await.unwrap_or(false) {
                    if kind == MediaKind::Audio {
                        self.status("Playing, muted: tap the speaker to turn the sound on.");
                    }
                    return;
                }
            }
            self.ui(|u| u.global::<Player>().set_loading(false));
            self.status("Whisker can't play that file's format. Hold it and choose Save to open it in another app.");
        }
        #[cfg(not(windows))]
        {
            let dir = media_dir(self.mgr.data_dir());
            let mut path = dir.join(&whisker_core::vault::random_secret()[..16]);
            path.set_extension(ext);
            let kept = async {
                whisker_core::stores::make_private_dir(&dir)?;
                tokio::fs::write(&path, bytes).await?;
                whisker_core::vault::owner_only(&path, false);
                anyhow::Ok(())
            }
            .await;
            if let Err(e) = kept {
                #[cfg(any(target_os = "linux", target_os = "android"))]
                self.ui(|u| u.global::<Player>().set_loading(false));
                return self.status(format!("Couldn't open it: {e:#}"));
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if here && player::available() {
                let (ui, p) = (self.ui.clone(), path.clone());
                if tokio::task::spawn_blocking(move || player::play(ui, id, p)).await.unwrap_or(false) {
                    if kind == MediaKind::Audio {
                        self.status("Playing, muted: tap the speaker to turn the sound on.");
                    }
                    return;
                }
                self.ui(|u| u.global::<Player>().set_loading(false));
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let _ = (here, id);
            #[cfg(not(target_os = "android"))]
            play_file(&path, kind == MediaKind::Video);
            // The phone's own decoders can't play it: another app may (it
            // reads it from memory; the copy kept to play is removed).
            #[cfg(target_os = "android")]
            {
                let bytes = tokio::fs::read(&path).await.unwrap_or_default();
                let _ = std::fs::remove_file(&path);
                if bytes.is_empty() {
                    return self.status("This phone can't play that file's format.");
                }
                let video = kind == MediaKind::Video;
                let mime = match ext {
                    "mp4" | "m4v" => "video/mp4",
                    "webm" => "video/webm",
                    "mkv" => "video/x-matroska",
                    "mov" => "video/quicktime",
                    "mp3" => "audio/mpeg",
                    "ogg" | "oga" | "opus" => "audio/ogg",
                    "m4a" => "audio/mp4",
                    "flac" => "audio/flac",
                    "wav" => "audio/wav",
                    _ if video => "video/*",
                    _ => "audio/*",
                };
                let name = format!("{}.{ext}", if video { "video" } else { "audio" });
                let allowed = self.settings.lock().unwrap().share_apps.clone();
                file_apps::offer(self.ui.clone(), allowed, name, mime.to_owned(), bytes, file_apps::How::View);
            }
        }
    }

    /// Says how far the download of `file` (message `id`) has got while it
    /// plays, until it's all here or something else is played.
    #[cfg(any(target_os = "linux", target_os = "android", windows))]
    fn show_downloading(&self, file: Arc<files::RemoteFile>, id: String) {
        let c = self.clone();
        self.rt.spawn(async move {
            let size = file.size().unwrap_or(0).max(1);
            let mut started = false;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                // Stopped, or another one is playing now. (It takes a
                // moment to count as loaded, and longer when the player
                // needs the end of the file first.)
                let loaded = player::is_loaded(&id);
                started |= loaded;
                // (Only this is still holding it: the player let it go.)
                if (started && !loaded) || Arc::strong_count(&file) == 1 {
                    return;
                }
                match file.downloading() {
                    Some((_, true)) => {}
                    Some((at, false)) if at < size => return c.status("The download stopped: the rest of it can't be played."),
                    _ => return,
                }
            }
        });
    }

    /// Starts playing `file` (message `id`) in the window while it streams.
    /// False when the player can't read it that way.
    #[cfg(any(target_os = "linux", target_os = "android", windows))]
    async fn play_streaming(&self, file: Arc<files::RemoteFile>, id: String) -> bool {
        let (ui, shown) = (self.ui.clone(), id.clone());
        #[cfg(target_os = "android")]
        let start = {
            let rt = tokio::runtime::Handle::current();
            move || player::play_remote(ui, id, file, rt)
        };
        #[cfg(not(target_os = "android"))]
        let start = {
            let Ok(relay) = files::Relay::serve(file).await else { return false };
            move || player::play_stream(ui, id, relay)
        };
        let played = tokio::task::spawn_blocking(start).await.unwrap_or(false);
        if !played {
            // Trying cleared the player: it shows the download instead.
            self.ui(move |u| {
                let p = u.global::<Player>();
                p.set_id(s(shown));
                p.set_loading(true);
                // From the files: big while it loads too.
                p.set_large(PLAY_BIG.load(std::sync::atomic::Ordering::Relaxed));
            });
        }
        played
    }

    /// Starts a batch of uploads the ✕ next to the status line can stop:
    /// returns its ticket for [`Ctl::upload_stopped`] and [`Ctl::stoppable`].
    fn uploads_start(&self) -> u64 {
        use std::sync::atomic::Ordering;
        self.uploading.fetch_add(1, Ordering::SeqCst);
        self.ui(|u| u.set_uploading(true));
        self.upload_stop.load(Ordering::SeqCst)
    }

    fn uploads_end(&self) {
        use std::sync::atomic::Ordering;
        if self.uploading.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.ui(|u| u.set_uploading(false));
        }
    }

    /// Whether the ✕ was pressed since the batch with `ticket` started.
    fn upload_stopped(&self, ticket: u64) -> bool {
        self.upload_stop.load(std::sync::atomic::Ordering::SeqCst) != ticket
    }

    /// Runs one upload, unless the ✕ stops it ("cancelled").
    async fn stoppable<T>(&self, ticket: u64, fut: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        let cancel = self.upload_cancel.clone();
        let stop = cancel.notified();
        tokio::pin!(stop);
        stop.as_mut().enable();
        if self.upload_stopped(ticket) {
            return Err(anyhow::anyhow!("cancelled"));
        }
        tokio::select! {
            r = fut => r,
            _ = stop => Err(anyhow::anyhow!("cancelled")),
        }
    }

    fn cancel_uploads(&self) {
        self.upload_stop.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.upload_cancel.notify_waiters();
        self.status("Stopping the uploads…");
    }

    /// Runs a download someone asked for, which the ✕ next to the status
    /// line can stop ("cancelled").
    async fn cancellable<T>(&self, fut: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        use std::sync::atomic::Ordering;
        let cancel = self.cancel.clone();
        let stop = cancel.notified();
        self.downloading.fetch_add(1, Ordering::SeqCst);
        self.ui(|u| u.set_downloading(true));
        let r = tokio::select! {
            r = fut => r,
            _ = stop => Err(anyhow::anyhow!("cancelled")),
        };
        if self.downloading.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.ui(|u| u.set_downloading(false));
        }
        r
    }

    /// Calls `show` with a download's percentage as it changes, until the
    /// returned task is stopped.
    fn watch_progress(&self, progress: Arc<whisker_core::media_fetch::Progress>, show: impl Fn(&Ctl, i32) + Send + 'static) -> tokio::task::JoinHandle<()> {
        let c = self.clone();
        self.rt.spawn(async move {
            let mut last = None;
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let now = progress.percent();
                if now.is_some() && now != last {
                    last = now;
                    show(&c, i32::from(now.unwrap_or(0)));
                }
            }
        })
    }

    /// Ctrl+V (or Paste) in the message box: files copied in a file manager
    /// (any number) or a copied picture (a screenshot, an image copied from
    /// a page) are queued to send, like "+". False when the clipboard holds
    /// neither, for the box to paste its text as usual. A picture goes into
    /// the RAM folder (wiped on lock) as a PNG.
    #[cfg(not(target_os = "android"))]
    fn paste_files(&self) -> bool {
        if self.st.lock().unwrap().room.is_none() {
            return false;
        }
        let Ok(mut clip) = arboard::Clipboard::new() else { return false };
        let files: Vec<PathBuf> = clip.get().file_list().unwrap_or_default().into_iter().filter(|p| p.is_file()).collect();
        if !files.is_empty() {
            for path in files {
                self.dropped(path);
            }
            return true;
        }
        let Ok(img) = clip.get_image() else { return false };
        let (w, h) = (img.width as u32, img.height as u32);
        let rgba = img.bytes.into_owned();
        let dir = media_dir(self.mgr.data_dir());
        let me = self.clone();
        self.spawn(async move {
            let made = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                let pic = image::RgbaImage::from_raw(w, h, rgba).ok_or_else(|| anyhow::anyhow!("the copied picture is damaged"))?;
                let mut b = [0u8; 8];
                getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("{e}"))?;
                let folder = dir.join(format!("pasted-{}", whisker_core::hex(&b)));
                std::fs::create_dir_all(&folder)?;
                let path = folder.join("image.png");
                pic.save_with_format(&path, image::ImageFormat::Png)?;
                Ok(path)
            })
            .await;
            match made {
                Ok(Ok(path)) => me.dropped(path),
                Ok(Err(e)) => me.status(format!("Couldn't paste the picture: {e:#}")),
                Err(e) => me.status(format!("Couldn't paste the picture: {e}")),
            }
        });
        true
    }

    /// Files pasted into Android's message box (already in memory): queued
    /// for the open room, like "+".
    fn files_pasted(&self, paths: Vec<PathBuf>) {
        {
            let mut st = self.st.lock().unwrap();
            if st.room.is_none() {
                drop(st);
                release_pending(paths);
                return self.status("Open a room first, then paste files into it.");
            }
            st.pending_files.extend(paths);
        }
        self.show_pending_files();
    }

    /// A file dragged onto the window: queued for the open room, like "+".
    #[cfg(not(target_os = "android"))]
    fn dropped(&self, path: PathBuf) {
        if !path.is_file() {
            return;
        }
        {
            let mut st = self.st.lock().unwrap();
            if st.room.is_none() {
                drop(st);
                return self.status("Open a room first, then drop files into it.");
            }
            if !st.pending_files.contains(&path) {
                st.pending_files.push(path);
            }
        }
        self.show_pending_files();
        // Not on a phone: the keyboard would cover the files just added.
        self.ui(|u| {
            if !u.global::<Prefs>().get_touch() {
                u.set_focus_request(u.get_focus_request() + 1);
            }
        });
    }

    async fn view_image(&self, key: &RoomKey, m: HistoryItem) {
        let Some(media) = m.media else { return };
        let id = m.event_id.to_string();
        self.ui(move |u| {
            u.set_viewer_id(s(id));
            u.set_viewer_image(Image::default());
            u.set_viewer_frames(ModelRc::default());
            u.set_viewer_open(true);
        });
        let Some(client) = self.mgr.client(key.0).await else { return };
        let progress = Arc::new(whisker_core::media_fetch::Progress::default());
        let watching = self.watch_progress(progress.clone(), |c, pct| c.ui(move |u| u.set_viewer_percent(pct)));
        let got = whisker_core::media_fetch::with_progress(progress, timeline::download_in(&client, &key.1, &media.source, None)).await;
        watching.abort();
        self.ui(|u| u.set_viewer_percent(0));
        let kind = media.mime.clone().unwrap_or_else(|| media.name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default());
        // Why the file itself couldn't be shown, when it couldn't.
        let mut problem: Option<String> = None;
        let mut decoded = match got {
            Ok(b) => {
                // A GIF whose message shows it still (it couldn't be fetched
                // before): the message plays it too from now on.
                let small = !self.st.lock().unwrap().animations.contains_key(&m.event_id);
                let r = tokio::task::spawn_blocking(move || {
                    let big = ui::decode_frames(&b, 1600, 1200);
                    let small = if small && big.is_some() { ui::decode_frames(&b, 720, 600) } else { None };
                    // A big photo or a panorama: again with room for it.
                    let still = decode_within(&b, 2560, 2560, false, false).or_else(|_| decode_within(&b, 2560, 2560, false, true));
                    (still, big, small)
                })
                .await
                .unwrap_or_else(|_| (Err("it couldn't be read".to_owned()), None, None));
                if let Some(f) = r.2 {
                    self.st.lock().unwrap().animations.insert(m.event_id.clone(), f);
                    self.update_message(key, &m.event_id);
                }
                match r.0 {
                    Ok(px) => (Some(px), r.1),
                    Err(why) => {
                        tracing::warn!("couldn't show the image {} ({kind}, {} bytes): {why}", m.event_id, media.size.unwrap_or_default());
                        problem = Some(why);
                        (None, None)
                    }
                }
            }
            Err(e) => {
                tracing::warn!("couldn't download the image {} ({}): {e:#}", m.event_id, media_address(&media.source));
                problem = Some(format!("it couldn't be downloaded: {e:#}"));
                (None, None)
            }
        };
        // The file couldn't be shown: a smaller copy can (the sender's
        // thumbnail, or one the server makes), as other apps would show.
        let mut smaller = false;
        if decoded.0.is_none() {
            let mut ways: Vec<(MediaSource, Option<u32>)> = Vec::new();
            if let Some(t) = &media.thumbnail {
                ways.push((t.clone(), None));
            }
            if matches!(media.source, MediaSource::Plain(_)) {
                ways.push((media.source.clone(), Some(1600)));
            }
            for (src, thumb) in ways {
                if self.current().as_ref() != Some(key) {
                    break;
                }
                if let Ok(b) = timeline::download_in(&client, &key.1, &src, thumb).await
                    && let Some(px) = tokio::task::spawn_blocking(move || decode(&b, 2560, 2560, false)).await.ok().flatten()
                {
                    decoded.0 = Some(px);
                    smaller = true;
                    break;
                }
            }
        }
        let save_hint = if cfg!(target_os = "android") { "hold it and pick Save or Share" } else { "right-click it and pick Save image…" };
        if let Some(why) = &problem {
            let kind = if kind.is_empty() { String::new() } else { format!(" ({kind})") };
            let m = if smaller {
                format!("Showing a smaller copy: the image itself{kind} can't be shown, as {why}. To see it whole, {save_hint} to open it in another app.")
            } else {
                format!("Couldn't open that image{kind}: {why}. To open it in another app, {save_hint}.")
            };
            self.status(m);
        }
        match decoded.0 {
            Some(px) => self.ui(move |u| {
                u.set_viewer_image(Image::from_rgba8(px));
                // GIFs and animated WebP play (and loop) in the viewer too.
                let (frames, ms) = decoded.1.map(|f| (f.0.iter().map(|p| Image::from_rgba8(p.clone())).collect::<Vec<_>>(), f.1)).unwrap_or_default();
                u.set_viewer_frames(ModelRc::new(VecModel::from(frames)));
                u.set_viewer_frame_ms(ms as i32);
            }),
            None => self.ui(|u| u.set_viewer_open(false)),
        }
    }

    /// Shows a user's profile card: name, avatar, role in this room and
    /// what we can do about them.
    async fn open_profile(&self, key: &RoomKey, user: OwnedUserId) {
        self.st.lock().unwrap().profile_user = Some((key.clone(), user.clone()));
        let Some(client) = self.mgr.client(key.0).await else { return };
        let Some(room) = client.get_room(&key.1) else { return };
        let me = client.user_id().map(ToOwned::to_owned);
        let (name0, avatar0) = timeline::member_profile(&room, &user).await;
        let name = name0.clone().unwrap_or_else(|| user.localpart().to_owned());
        let (initial, hue) = initial_hue(&name);
        let (uid, quick_name, is_me0) = (user.to_string(), name.clone(), me.as_ref() == Some(&user));
        self.ui(move |u| {
            // The card may already be open (opened instantly by the UI); keep its picture.
            let mut p = u.get_profile();
            if p.user_id != uid.as_str() {
                p = Profile { user_id: s(&uid), name: s(&quick_name), initial: initial.clone(), hue, ..Default::default() };
            }
            p.is_me = is_me0;
            u.set_profile(p);
            u.set_profile_loading(true);
            u.set_profile_open(true);
        });

        // Role and permissions in this room.
        let (role, can_kick, can_ban, (level_now, can_set_level, max_level)) =
            match (room.power_levels().await, &me) {
                (Ok(pl), Some(me)) => {
                    use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
                    let level: i64 = match pl.for_user(&user) {
                        UserPowerLevel::Int(i) => i.into(),
                        _ => i64::MAX,
                    };
                    // A creator (who outranks everyone) gives up to the usual admin level.
                    let mine: i64 = match pl.for_user(me) {
                        UserPowerLevel::Int(i) => i.into(),
                        _ => 100,
                    };
                    let levels = (
                        if level == i64::MAX {
                            -1
                        } else {
                            level.clamp(-1_000_000, 1_000_000) as i32
                        },
                        pl.user_can_change_user_power_level(me, &user),
                        mine.clamp(-1_000_000, 1_000_000) as i32,
                    );
                    let role = match level {
                        i64::MAX => "Creator".to_owned(),
                        100.. => "Admin".to_owned(),
                        50..=99 => "Moderator".to_owned(),
                        1..=49 => format!("Power {level}"),
                        _ => String::new(),
                    };
                    (
                        role,
                        pl.user_can_kick_user(me, &user),
                        pl.user_can_ban_user(me, &user),
                        levels,
                    )
                }
                _ => (String::new(), false, false, (0, false, 0)),
            };
        // Server profile may be newer than this room's member info.
        let (name, avatar_mxc) = match client.account().fetch_user_profile_of(&user).await {
            Ok(p) => (
                p.get_static::<matrix_sdk::ruma::profile::DisplayName>().ok().flatten().or(name0).unwrap_or(name),
                p.get_static::<matrix_sdk::ruma::profile::AvatarUrl>().ok().flatten().or(avatar0),
            ),
            Err(_) => (name0.unwrap_or(name), avatar0),
        };
        // The server's small copy; when that's too small for the card
        // (blocky at this size), the picture itself if it isn't huge.
        let bytes = match &avatar_mxc {
            Some(m) => match timeline::thumbnail(&client, m, 256).await {
                Ok(b) if !at_least(&b, 200) => match timeline::download(&client, &MediaSource::Plain(m.clone()), None).await {
                    Ok(full) if full.len() <= 8 * 1024 * 1024 => Some(full),
                    _ => Some(b),
                },
                Ok(b) => Some(b),
                Err(_) => None,
            },
            None => None,
        };
        let px = match (&avatar_mxc, bytes) {
            (Some(m), Some(b)) => {
                let (big, small) = tokio::task::spawn_blocking(move || (decode(&b, 256, 256, true), decode(&b, AVATAR_PX, AVATAR_PX, true))).await.unwrap_or((None, None));
                // The same picture next to their messages, if it hadn't loaded there.
                if let Some(small) = small {
                    let mut cache = self.avatars.lock().unwrap();
                    if !matches!(cache.get(m), Some(Some(_))) {
                        cache.insert(m.clone(), Some(small));
                        drop(cache);
                        self.loading.lock().unwrap().remove(m.as_str());
                        let c = self.clone();
                        self.spawn(async move { c.show_messages().await });
                    }
                }
                big
            }
            _ => None,
        };
        let has_dm = client.get_dm_room(&user).is_some();
        // 2 verified, 1 can be verified, 0 nothing to verify.
        let verified = if me.as_ref() == Some(&user) {
            i32::from(whisker_core::verify::own_session(&client).await)
        } else {
            match client.encryption().request_user_identity(&user).await {
                Ok(Some(i)) if i.has_verification_violation() => 3,
                Ok(Some(i)) if i.is_verified() => 2,
                Ok(Some(_)) => 1,
                _ => 0,
            }
        };
        // Their logins, verified ones first.
        let mut sessions: Vec<(String, String, bool)> = match client.encryption().get_user_devices(&user).await {
            Ok(list) => list.devices().map(|d| (d.display_name().unwrap_or("Unnamed session").to_owned(), d.device_id().to_string(), d.is_verified())).collect(),
            Err(_) => Vec::new(),
        };
        sessions.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
        let (initial, hue) = initial_hue(&name);
        let is_me = me.as_ref() == Some(&user);
        let sees_reads = self.mgr.sends_reads_to(key.0, &user).await;
        let user_id = user.to_string();
        self.ui(move |u| {
            if u.get_profile().user_id != user_id.as_str() {
                return;
            }
            u.set_profile(Profile {
                user_id: s(&user_id),
                name: s(name),
                initial,
                hue,
                avatar: px.map(Image::from_rgba8).unwrap_or_else(|| u.get_profile().avatar),
                role: s(role),
                is_me,
                can_kick,
                can_ban,
                level: level_now,
                can_set_level,
                max_level,
                has_dm,
                sees_reads,
                verified,
                sessions: ModelRc::new(VecModel::from(
                    sessions.iter().map(|(name, id, v)| SessionItem { name: s(name), id: s(id), verified: *v }).collect::<Vec<_>>(),
                )),
            });
            u.set_profile_loading(false);
        });
    }

    async fn profile_action(&self, action: String, user: String) {
        let Ok(user) = OwnedUserId::try_from(user) else { return };
        let Some((key, room)) = self.current_room().await else { return };
        let Some(client) = self.mgr.client(key.0).await else { return };
        let close = |c: &Self| c.ui(|u| u.set_profile_open(false));
        match action.as_str() {
            "message" => {
                close(self);
                let dm = match client.get_dm_room(&user) {
                    Some(r) => Ok(r),
                    None => {
                        self.status(format!("Starting a chat with {user}…"));
                        client.create_dm(&user).await
                    }
                };
                match dm {
                    Ok(r) => {
                        self.status("");
                        let id = r.room_id().to_string();
                        self.ui(|u| u.set_pane(2));
                        self.select_room(id).await;
                    }
                    Err(e) => self.status(format!("Couldn't start a chat: {e}")),
                }
            }
            "mention" => {
                close(self);
                let name = timeline::member_profile(&room, &user).await.0.unwrap_or_else(|| user.localpart().to_owned());
                let pill = format!("[{name}](https://matrix.to/#/{user}) ");
                self.ui(move |u| {
                    let d = u.get_draft();
                    u.set_draft(s(format!("{d}{pill}")));
                });
            }
            a if a.starts_with("level:") => {
                let Ok(level) = a["level:".len()..].parse::<i64>() else {
                    return;
                };
                let act = ModAction::SetPowerLevel {
                    user: user.clone(),
                    level,
                };
                match act.apply(&room).await {
                    Ok(()) => {
                        self.status(format!("Done: {act}"));
                        // Show the new role (and what may still be changed).
                        self.open_profile(&key, user).await;
                    }
                    Err(e) => self.status(format!("Couldn't change the role: {e}")),
                }
            }
            "kick" | "ban" => {
                close(self);
                let a = if action == "kick" {
                    ModAction::Kick { user, reason: None }
                } else {
                    ModAction::Ban { user, reason: None }
                };
                self.status(match a.apply(&room).await {
                    Ok(()) => format!("Done: {a}"),
                    Err(e) => format!("Failed: {e}"),
                });
            }
            "verify" => {
                let name = timeline::member_profile(&room, &user).await.0.unwrap_or_else(|| user.localpart().to_owned());
                let is_self = client.user_id() == Some(&*user);
                self.ui(move |u| {
                    u.set_verify_name(s(&name));
                    u.set_verify_self(is_self);
                    u.set_verify_state(s("waiting"));
                    u.set_verify_message(s(""));
                    u.set_verify_open(true);
                });
                if let Err(e) = whisker_core::verify::start(&client, &self.mgr.event_sender(), key.0, &user).await {
                    let m = format!("{e:#}");
                    self.ui(move |u| {
                        u.set_verify_state(s("cancelled"));
                        u.set_verify_message(s(m));
                    });
                }
            }
            "reads-on" | "reads-off" => {
                let on = action == "reads-on";
                if let Err(e) = self.mgr.set_sends_reads_to(key.0, &user, on).await {
                    self.status(format!("Couldn't save that: {e}"));
                    return;
                }
                let uid = user.to_string();
                self.ui(move |u| {
                    let mut p = u.get_profile();
                    if p.user_id == uid.as_str() {
                        p.sees_reads = on;
                        u.set_profile(p);
                    }
                });
                // Where it now applies, they see you're up to date right away.
                if on {
                    self.mark_read(&key).await;
                }
            }
            "ignore" => {
                close(self);
                self.status(match client.account().ignore_user(&user).await {
                    Ok(()) => format!("Blocked {user}. Their messages and typing won't show (Settings → General → Filters to unblock)."),
                    Err(e) => format!("Couldn't block: {e}"),
                });
            }
            _ => {}
        }
    }

    fn set_notify_level(&self, level: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.notify_level = level.clamp(0, 3);
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_notify_level(prefs.notify_level);
        }
    }

    fn remember_volume(&self, level: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.volume = level.clamp(1, 100);
        self.save_settings();
    }

    /// The Invidious server from Settings, when one is set and makes sense.
    fn invidious(&self) -> Option<whisker_core::link_preview::Url> {
        let typed = self.settings.lock().unwrap().invidious.clone();
        (!typed.trim().is_empty()).then(|| whisker_core::link_preview::invidious_base(&typed).ok()).flatten()
    }

    fn set_invidious(&self, typed: String) {
        let typed = typed.trim().to_owned();
        let ok = typed.is_empty() || whisker_core::link_preview::invidious_base(&typed).is_ok();
        {
            let mut prefs = self.settings.lock().unwrap();
            prefs.invidious = typed.clone();
            self.save_settings();
        }
        let here = ok && !typed.is_empty();
        // YouTube cards made the other way are made again the new way.
        self.st.lock().unwrap().link_cards.retain(|_, c| whisker_core::link_preview::Url::parse(&c.url).ok().and_then(|u| whisker_core::link_preview::youtube_id(&u)).is_none());
        self.ui(move |u| u.global::<Prefs>().set_youtube_here(here));
        if !ok {
            self.status("That isn't an Invidious server's address (like yewtu.be, using https).");
        }
    }

    /// Plays the YouTube video a message links to, in the message: fetched
    /// whole through the Invidious server (so YouTube never sees this
    /// device) into the RAM folder, then played like a sent video. Without
    /// a server it opens in the browser.
    async fn play_youtube(&self, key: &RoomKey, m: HistoryItem) {
        let url = self.st.lock().unwrap().link_cards.get(&m.event_id).map(|c| c.url.clone());
        let Some(url) = url else { return };
        let Some(id) = whisker_core::link_preview::Url::parse(&url).ok().and_then(|u| whisker_core::link_preview::youtube_id(&u)) else { return };
        let Some(base) = self.invidious() else {
            self.ui(move |u| u.invoke_open_link(s(url)));
            return;
        };
        let proxy = self.mgr.fetch_proxy(key.0, base.as_str()).await;
        let event = m.event_id.to_string();
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        let here = player::available();
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        let here = false;
        #[cfg(any(target_os = "linux", target_os = "android", windows))]
        if here {
            player::stop(&self.ui);
            let id = event.clone();
            self.ui(move |u| {
                let p = u.global::<Player>();
                p.set_id(s(id));
                p.set_loading(true);
            });
        }
        let shown = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let c = self.clone();
        let progress = move |got: u64, total: u64| {
            if total == 0 {
                return;
            }
            let pct = (got.min(total) * 100 / total) as u8;
            if shown.swap(pct, std::sync::atomic::Ordering::Relaxed) != pct {
                c.ui(move |u| u.global::<Player>().set_progress(i32::from(pct)));
            }
        };
        let r = self
            .cancellable(async {
                let bytes = whisker_core::link_preview::youtube_video(&base, &id, proxy.as_deref(), &progress).await?;
                let Some(ext) = timeline::sniff_media(&bytes) else { anyhow::bail!("the server didn't send a video") };
                anyhow::Ok((bytes, ext))
            })
            .await;
        self.ui(|u| u.global::<Player>().set_progress(0));
        match r {
            Ok((bytes, ext)) => self.play_downloaded(event, bytes, ext, here, MediaKind::Video).await,
            Err(e) => {
                #[cfg(any(target_os = "linux", target_os = "android", windows))]
                self.ui(|u| u.global::<Player>().set_loading(false));
                self.status(if e.to_string() == "cancelled" { "Download cancelled.".to_owned() } else { format!("Couldn't play it: {e:#}") });
            }
        }
    }

    fn set_link_previews(&self, mode: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.link_previews = mode.clamp(0, 2);
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_link_previews(prefs.link_previews);
        }
    }

    fn set_key_sharing(&self, mode: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.key_sharing = mode.clamp(0, 2);
        self.save_settings();
        self.mgr.set_key_sharing(prefs.key_sharing as u8);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_key_sharing(prefs.key_sharing);
        }
    }

    fn set_menu_entry(&self, key: String, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        let (mark, set) = if MENU_OFF_BY_DEFAULT.contains(&key.as_str()) { (format!("+{key}"), on) } else { (key, !on) };
        if set {
            prefs.menu_hidden.insert(mark);
        } else {
            prefs.menu_hidden.remove(&mark);
        }
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            apply_menu(&u, &prefs.menu_hidden);
        }
    }

    /// The vault a new Filters rule goes into: the one of the account
    /// being looked at, else the first vault opened.
    fn rules_vault(&self) -> Option<VaultId> {
        let st = self.st.lock().unwrap();
        st.account.and_then(|a| st.account_vaults.get(&a).cloned()).or_else(|| st.main_vault.clone()).filter(|v| st.vault_rules.contains_key(v))
    }

    /// Each open vault's rules, as changed, saved into it.
    async fn save_vault_rules(&self, changed: Vec<(VaultId, Vec<filters::MediaRule>)>) {
        for (v, rules) in changed {
            if let Err(e) = self.mgr.set_extra(&v, filters::VAULT_KEY, &rules).await {
                self.settings_msg(format!("Couldn't save the filter: {e:#}"));
            }
            self.st.lock().unwrap().vault_rules.insert(v, rules);
        }
        self.vault_rules_changed();
    }

    /// Adds or changes a Filters rule (all kinds off takes it away). It's
    /// kept in the vault of the account being looked at; changing kinds
    /// changes it in every open vault that has it.
    async fn set_media_rule(&self, who: String, pictures: bool, videos: bool, files: bool) {
        let Some(who) = filters::tidy(&who) else {
            self.settings_msg(format!("“{}” isn't a server (x.org) or a person (@name:x.org).", who.trim()));
            return;
        };
        let Some(home) = self.rules_vault() else {
            return self.settings_msg("Unlock a vault first: filters are kept in it.");
        };
        let rule = filters::MediaRule { who: who.clone(), pictures, videos, files };
        let on = pictures || videos || files;
        let changed: Vec<(VaultId, Vec<filters::MediaRule>)> = {
            let st = self.st.lock().unwrap();
            st.vault_rules
                .iter()
                .filter_map(|(v, rules)| {
                    let mut rules = rules.clone();
                    let had = rules.iter().position(|r| r.who == who);
                    match had {
                        Some(i) if on => rules[i] = rule.clone(),
                        Some(i) => drop(rules.remove(i)),
                        None if on && *v == home => rules.push(rule.clone()),
                        None => return None,
                    }
                    Some((v.clone(), rules))
                })
                .collect()
        };
        self.save_vault_rules(changed).await;
    }

    /// Takes a Filters rule away, from every open vault.
    async fn remove_media_rule(&self, who: String) {
        let changed: Vec<(VaultId, Vec<filters::MediaRule>)> = {
            let st = self.st.lock().unwrap();
            st.vault_rules
                .iter()
                .filter(|(_, rules)| rules.iter().any(|r| r.who == who))
                .map(|(v, rules)| (v.clone(), rules.iter().filter(|r| r.who != who).cloned().collect()))
                .collect()
        };
        self.save_vault_rules(changed).await;
    }

    /// The rules of every open vault, in force and listed in Settings.
    fn vault_rules_changed(&self) {
        let rules = filters::merged(self.st.lock().unwrap().vault_rules.values());
        self.rules_changed(rules);
    }

    fn rules_changed(&self, rules: Vec<filters::MediaRule>) {
        filters::set_rules(&rules);
        self.ui(move |u| apply_rules(u, &rules));
        // The open chat and its files list follow at once (a picture let
        // through again loads then).
        let c = self.clone();
        self.spawn(async move {
            c.show_messages().await;
            c.show_thread().await;
            c.show_files_list(false);
            if let Some(key) = c.current_room().await.map(|(k, _)| k) {
                let items = c.st.lock().unwrap().messages.get(&key).cloned().unwrap_or_default();
                c.fetch_pictures(&key, &items);
            }
        });
    }

    /// The people each account blocked (Matrix's ignore list), for
    /// Settings → Filters.
    async fn load_blocked(&self) {
        let mut rows = Vec::new();
        for a in self.mgr.accounts().await.into_iter().filter(|a| a.kind == AccountKind::Human) {
            let Some(client) = self.mgr.client(a.id).await else { continue };
            let mut users = client.subscribe_to_ignore_user_list_changes().get();
            users.sort();
            let name = if a.display_name.is_empty() { a.user_id.clone() } else { a.display_name.clone() };
            rows.extend(users.into_iter().map(|u| (a.id.to_string(), name.clone(), u)));
        }
        self.ui(move |u| {
            let f = u.global::<Filters>();
            let rows: Vec<BlockedRow> = rows.iter().map(|(id, name, user)| BlockedRow { account: s(id), account_name: s(name), user: s(user) }).collect();
            f.set_blocked(ModelRc::new(VecModel::from(rows)));
            f.set_blocked_loaded(true);
        });
    }

    async fn unblock(&self, account: String, user: String) {
        let (Ok(account), Ok(user)) = (account.parse::<AccountId>(), OwnedUserId::try_from(user)) else { return };
        let Some(client) = self.mgr.client(account).await else { return };
        match client.account().unignore_user(&user).await {
            Ok(()) => self.settings_msg(format!("Unblocked {user}. Their messages come back as the server sends them again.")),
            Err(e) => self.settings_msg(format!("Couldn't unblock {user}: {e}")),
        }
        self.load_blocked().await;
    }

    fn set_clear_command(&self, cmd: String) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.clear_command = cmd.trim().to_owned();
        self.save_settings();
    }

    async fn clear_messages(&self, n: i32) {
        let Some((key, room)) = self.current_room().await else { return };
        // Bookmarked messages stay: they go only when deleted one by one.
        let keep: HashSet<String> = self.bookmarks_of(key.0).into_iter().filter(|b| !b.removed && b.room == key.1.as_str()).map(|b| b.event).collect();
        // Decided here, not by what the dialog said: only your own unless
        // the room lets you delete other people's.
        let own = match clear_rights(&room).await {
            (true, _) => None,
            (false, true) => room.client().user_id().map(ToOwned::to_owned),
            _ => {
                self.status("This room doesn't let you delete messages.");
                return;
            }
        };
        let what = if own.is_some() { "your messages" } else { "messages" };
        let of = if own.is_some() { "of your messages" } else { "messages" };
        self.status(format!("Clearing {what}…"));
        let me = self.clone();
        let limit = usize::try_from(n).ok().filter(|n| *n > 0);
        match timeline::clear_room(&room, limit, own.as_deref(), &keep, move |done| me.status(format!("Clearing {what}… {done} deleted"))).await {
            Ok((done, 0)) => self.status(format!("Deleted {done} {of}.")),
            Ok((done, failed)) => self.status(format!("Deleted {done} {of}; {failed} couldn't be deleted.")),
            Err(e) => self.status(format!("Couldn't clear messages: {e:#}")),
        }
    }

    /// A new media cache limit (MB), for open accounts too.
    fn set_media_cache(&self, mb: i32) {
        let mb = mb.clamp(20, 4000);
        {
            let mut prefs = self.settings.lock().unwrap();
            prefs.media_cache_mb = mb;
            self.save_settings();
        }
        self.mgr.set_media_cache_limit(mb as u64 * 1024 * 1024);
        self.ui(move |u| u.global::<Prefs>().set_media_cache_mb(mb));
        let c = self.clone();
        self.spawn(async move {
            c.mgr.apply_media_cache_limit().await;
            c.show_media_cache_used().await;
        });
    }

    /// Shows how much the media caches hold now, on the Settings page.
    async fn show_media_cache_used(&self) {
        let used = self.mgr.media_cache_used().await;
        let text = if used >= 1024 * 1024 { format!("{} MB", used / (1024 * 1024)) } else { format!("{} KB", used / 1024) };
        self.ui(move |u| u.global::<Prefs>().set_media_cache_used(s(text)));
    }

    /// One upload setting changed (`key` as the Settings page names it).
    fn set_upload(&self, key: &str, v: i32) {
        use whisker_core::upload::{Convert, ThumbFormat};
        // Not upload settings, but they come the same way.
        match key {
            "media-cache-mb" => return self.set_media_cache(v),
            "media-in-vault" => {
                let on = v != 0;
                {
                    let mut prefs = self.settings.lock().unwrap();
                    prefs.media_in_vault = on;
                    self.save_settings();
                }
                self.mgr.set_media_in_vault(on);
                self.ui(move |u| u.global::<Prefs>().set_media_in_vault(on));
                // Off: the copy already in the vault goes now.
                if !on {
                    let mgr = self.mgr.clone();
                    return self.spawn(async move {
                        for v in mgr.open_vaults().await {
                            let _ = mgr.persist(&v).await;
                        }
                    });
                }
                return;
            }
            "media-cache-clear" => {
                let c = self.clone();
                self.ui(|u| u.global::<Prefs>().set_media_cache_used(s("clearing…")));
                return self.spawn(async move {
                    c.mgr.clear_media_cache().await;
                    c.show_media_cache_used().await;
                });
            }
            _ => {}
        }
        let mut prefs = self.settings.lock().unwrap();
        let u = &mut prefs.upload;
        let on = v != 0;
        match key {
            "strip" => u.strip_metadata = on,
            "hash" => u.hash_names = on,
            "convert" => {
                u.convert = [Convert::Keep, Convert::Jpeg, Convert::Png]
                    .get(v as usize)
                    .copied()
                    .unwrap_or_default()
            }
            "quality" => u.quality = v.clamp(1, 100) as u8,
            "thumbs" => u.thumbnails = on,
            "thumb-format" => {
                u.thumb_format = if v == 1 {
                    ThumbFormat::Png
                } else {
                    ThumbFormat::Jpeg
                }
            }
            "thumb-quality" => u.thumb_quality = v.clamp(1, 100) as u8,
            "encrypt" => u.always_encrypt = on,
            _ => return,
        }
        self.save_settings();
        let u = prefs.upload.clone();
        drop(prefs);
        self.ui(move |ui| show_upload_prefs(&ui.global::<Prefs>(), &u));
    }

    fn set_ask_room_servers(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.ask_room_servers = on;
        self.save_settings();
        whisker_core::media_fetch::set_ask_room_servers(on);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_ask_room_servers(on);
        }
    }

    fn set_ask_file_servers(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.ask_file_servers = on;
        self.save_settings();
        whisker_core::media_fetch::set_ask_file_servers(on);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_ask_file_servers(on);
        }
    }

    fn set_security_notes(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.security_notes = on;
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_security_notes(on);
        }
    }

    fn set_link_posters(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.link_posters = on;
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_link_posters(on);
        }
    }

    /// Settings → Writing: light fixes ("fix") or unified wording ("unify").
    fn set_writing(&self, which: &str, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        match which {
            "fix" => prefs.light_fixes = on,
            "unify" => prefs.unify_writing = on,
            _ => return,
        }
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            match which {
                "fix" => u.global::<Prefs>().set_light_fixes(on),
                _ => u.global::<Prefs>().set_unify_writing(on),
            }
        }
    }

    fn set_spell_check(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.spell_check = on;
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_spell_check(on);
            spell_marks::set_on(&u, on);
        }
    }

    /// Keeps a word added to the dictionary, in the open account's vault.
    async fn save_spell_word(&self, word: String) {
        let vault = match self.current() {
            Some(key) => self.vault_of(key.0).await,
            None => None,
        }
        .or_else(|| self.st.lock().unwrap().active_vault.clone());
        let Some(vault) = vault else { return };
        let mut words: Vec<String> = self
            .mgr
            .extra(&vault, spell::VAULT_KEY)
            .await
            .unwrap_or_default();
        let word = word.to_lowercase();
        if !words.contains(&word) {
            words.push(word);
            words.sort();
            if let Err(e) = self.mgr.set_extra(&vault, spell::VAULT_KEY, &words).await {
                self.status(format!("Couldn't save the word: {e:#}"));
            }
        }
    }

    fn set_large_videos(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.large_videos = on;
        self.save_settings();
        drop(prefs);
        ui::LARGE_VIDEOS.store(on, std::sync::atomic::Ordering::Relaxed);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_large_videos(on);
        }
        // The videos in the open chat take their new size now.
        let c = self.clone();
        self.spawn(async move {
            c.show_messages().await;
            c.show_thread().await;
        });
    }

    fn set_voice_calls(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.voice_calls = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_voice_calls(on);
        }
        // Turned off in the middle of a call: it's hung up.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if !on {
            let c = self.clone();
            self.spawn(async move { c.call_hangup().await });
        }
    }

    fn set_change_voice(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.change_voice = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_change_voice(on);
        }
    }

    fn set_voice_messages(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.voice_messages = on;
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_voice_messages(on);
        }
    }

    // ---- voice messages ----

    /// Starts recording a voice message (asking for the microphone first on
    /// phones), and keeps the recording bar's time and bars moving.
    fn voice_start(&self) {
        let c = self.clone();
        std::thread::spawn(move || match voice::start() {
            Ok(()) => {
                c.ui(|u| {
                    u.set_record_time(s("0:00"));
                    u.set_recording(true);
                });
                while voice::recording() {
                    if let Some((t, levels)) = voice::progress(40) {
                        let secs = t.as_secs().min(voice::MAX_LENGTH.as_secs());
                        let time = format!("{}:{:02}", secs / 60, secs % 60);
                        c.ui(move |u| {
                            u.set_record_time(s(time));
                            u.set_record_levels(ModelRc::new(VecModel::from(levels)));
                        });
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => c.status(e),
        });
    }

    fn voice_cancel(&self) {
        self.ui(|u| u.set_recording(false));
        std::thread::spawn(voice::cancel);
    }

    /// Stops the recording and sends it to the room that's open.
    fn voice_send(&self) {
        self.ui(|u| u.set_recording(false));
        let c = self.clone();
        self.spawn(async move {
            let Some((_, room)) = c.current_room().await else {
                voice::cancel();
                return;
            };
            match tokio::task::spawn_blocking(voice::finish).await {
                Ok(Ok(r)) => {
                    c.status("Sending the voice message…");
                    let opts = c.settings.lock().unwrap().upload.clone();
                    match timeline::send_voice(&room, r.data, r.mime, r.ext, r.duration, r.waveform, &opts).await {
                        Ok(()) => c.status(""),
                        Err(e) => c.status(format!("Couldn't send the voice message: {e:#}")),
                    }
                }
                Ok(Err(e)) => c.status(e),
                Err(_) => {}
            }
        });
    }

    fn set_send_reads(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.send_reads = on;
        self.save_settings();
        self.mgr.set_reads_to_everyone(on);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_send_reads(on);
        }
    }

    fn set_send_typing(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.send_typing = on;
        self.save_settings();
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_send_typing(on);
        }
    }

    /// Shows a desktop notification for a new message when it should:
    /// not our own (or our other accounts'), not old, not in the room you're
    /// looking at, not for an AI account, and following the room's setting
    /// (all messages, mentions only, or muted; by default DMs and mentions).
    async fn maybe_notify(&self, account: AccountId, room_id: OwnedRoomId, sender: OwnedUserId, sender_name: Option<String>, body: String, ts: MilliSecondsSinceUnixEpoch) {
        use matrix_sdk::notification_settings::RoomNotificationMode as Mode;
        let detail = notify::Detail::from_index(self.settings.lock().unwrap().notify_level);
        if detail == notify::Detail::Off || !self.st.lock().unwrap().synced.contains(&account) {
            return;
        }
        let age = MilliSecondsSinceUnixEpoch::now().get().saturating_sub(ts.get());
        if age > UInt::from(120_000u32) {
            return;
        }
        let key = (account, room_id.clone());
        let looking = {
            let st = self.st.lock().unwrap();
            st.account == Some(account) && st.room.as_ref() == Some(&room_id) && st.last_activity.is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        };
        let accounts = self.mgr.accounts().await;
        let me = accounts.iter().find(|a| a.id == account);
        if looking || me.is_none_or(|a| a.kind == AccountKind::Agent) || self.st.lock().unwrap().own_ids.contains(sender.as_str()) {
            return;
        }
        // A hidden vault's rooms and people must not reach the desktop's
        // notification history (or a locked screen): just "New message",
        // and not kept in that history at all.
        let hidden = me.is_some_and(|a| self.st.lock().unwrap().main_vault.as_ref().is_some_and(|m| m != &a.vault));
        let detail = if hidden && detail != notify::Detail::Off { notify::Detail::Nothing } else { detail };
        let Some(client) = self.mgr.client(account).await else { return };
        let Some(room) = client.get_room(&room_id) else { return };
        let direct = room.is_direct().await.unwrap_or(false) || room.joined_members_count() <= 2;
        let mut names = vec![sender_of_me(&client), me.map(|a| a.display_name.clone()).unwrap_or_default()];
        names.retain(|n| n.chars().count() > 1);
        let mentioned = whisker_agent::memory::mentioned(&body, &names);
        let mode = room.notification_mode().await;
        let wanted = match mode {
            Some(Mode::Mute) => false,
            Some(Mode::AllMessages) => true,
            Some(Mode::MentionsAndKeywordsOnly) => mentioned,
            None => direct || mentioned,
        };
        if !wanted {
            return;
        }
        let who = sender_name.unwrap_or_else(|| sender.localpart().to_owned());
        let room_name = timeline::room_name(&room).await;
        let text = if timeline::is_undecryptable(&body) { "Encrypted message".to_owned() } else { body };
        let Some((summary, text)) = notify::content(detail, &who, &room_name, direct, &text) else { return };
        // One notification per room: a newer message replaces it.
        let replaces = self.st.lock().unwrap().notified.get(&key).filter(|(_, t)| t.elapsed() < Duration::from_secs(300)).map_or(0, |n| n.0);
        if let Ok(Some(id)) = tokio::task::spawn_blocking(move || notify::show(&summary, &text, replaces, hidden)).await {
            self.st.lock().unwrap().notified.insert(key, (id, Instant::now()));
        }
    }

    /// "Bob is typing…" under the open room.
    async fn show_typing(&self, key: &RoomKey) {
        let users = self.st.lock().unwrap().typing.get(key).cloned().unwrap_or_default();
        let room = self.mgr.client(key.0).await.and_then(|c| c.get_room(&key.1));
        let mut names = Vec::new();
        for u in &users {
            let n = match &room {
                Some(r) => timeline::member_profile(r, u).await.0,
                None => None,
            };
            names.push(n.unwrap_or_else(|| u.localpart().to_owned()));
        }
        let text = match names.as_slice() {
            [] => String::new(),
            [a] => format!("{a} is typing…"),
            [a, b] => format!("{a} and {b} are typing…"),
            [a, b, rest @ ..] => format!("{a}, {b} and {} more are typing…", rest.len()),
        };
        self.ui(move |u| u.set_typing_text(s(text)));
    }

    /// The draft changed: offer @-mentions or :emoji: for the word being
    /// typed, and say we're typing if that's on.
    async fn draft_edited(&self, text: String) {
        // Typing counts as use for auto-lock.
        self.touch();
        // A finished `:name:` becomes its emoji straight away.
        let word = last_word(&text);
        if let Some(e) = word
            .strip_prefix(':')
            .and_then(|w| w.strip_suffix(':'))
            .filter(|n| {
                let st = self.st.lock().unwrap();
                !n.is_empty() && !st.stickers.iter().any(|(_, x)| x.name == *n) && !st.emoji.iter().any(|(_, x)| x.name == *n)
            })
            .and_then(emoji::shortcode)
        {
            let new = format!("{}{e}", &text[..text.len() - word.len()]);
            self.st.lock().unwrap().draft = new.clone();
            self.ui(move |u| {
                u.set_suggestions(ModelRc::default());
                u.set_draft(s(&new));
                u.set_cursor_at(new.len() as i32);
                u.set_cursor_request(u.get_cursor_request() + 1);
            });
            return;
        }
        self.st.lock().unwrap().draft = text.clone();
        // (label, detail, insert, kind); built into Slint rows on the UI thread.
        let mut out: Vec<(String, String, String, i32)> = Vec::new();
        let mut pics: HashMap<String, Pixels> = HashMap::new();
        if let Some(q) = word.strip_prefix('@').filter(|q| !q.is_empty()) {
            if let Some((key, room)) = self.current_room().await {
                for (user, name) in best_members(&self.members(&key, &room).await, q).into_iter().take(6) {
                    out.push((name.clone(), user.to_string(), name, 0));
                }
            }
        } else if let Some(q) = word.strip_prefix(':').filter(|q| !q.is_empty() && !q.contains(':')) {
            let found: Vec<Sticker> = {
                let st = self.st.lock().unwrap();
                let list: Vec<Sticker> = st.stickers.iter().map(|(_, x)| x.clone()).collect();
                let found: Vec<Sticker> = stickers::suggest(&list, q).into_iter().take(4).cloned().collect();
                for x in &found {
                    if let Some(Some(p)) = st.sticker_pics.get(&x.name) {
                        pics.insert(x.name.clone(), p.clone());
                    }
                }
                found
            };
            if found.iter().any(|x| !pics.contains_key(&x.name)) {
                self.load_sticker_pics();
            }
            for x in &found {
                let tag = format!(":{}:", x.name);
                out.push((x.name.clone(), format!("{tag} · sticker"), tag, 2));
            }
            // Your custom emoji (their pictures under "emoji:name").
            let custom: Vec<Sticker> = {
                let st = self.st.lock().unwrap();
                let list: Vec<Sticker> = st.emoji.iter().map(|(_, x)| x.clone()).collect();
                let found: Vec<Sticker> = stickers::suggest(&list, q).into_iter().take(4).cloned().collect();
                for x in &found {
                    if let Some(Some(p)) = st.sticker_pics.get(&format!("emoji:{}", x.name)) {
                        pics.insert(format!("emoji:{}", x.name), p.clone());
                    }
                }
                found
            };
            for x in &custom {
                let tag = format!(":{}:", x.name);
                out.push((x.name.clone(), format!("{tag} · your emoji"), tag, 3));
            }
            for e in emoji::suggest(q).into_iter().take(8) {
                out.push((e.to_owned(), format!(":{}:", emoji::name_of(e)), e.to_owned(), 1));
            }
        }
        // Made for this text: the box may have moved on (sent, emptied,
        // another room) while they were looked up, and they'd stay open.
        let made_for = text.clone();
        self.ui(move |u| {
            if u.get_draft().as_str() != made_for {
                return;
            }
            let rows: Vec<Suggestion> = out
                .iter()
                .map(|(label, detail, insert, kind)| Suggestion {
                    picture: match kind {
                        1 => ui::emoji_image(label),
                        2 => pics.get(label).map(|p| Image::from_rgba8(p.clone())).unwrap_or_default(),
                        3 => pics.get(&format!("emoji:{label}")).map(|p| Image::from_rgba8(p.clone())).unwrap_or_default(),
                        _ => Image::default(),
                    },
                    label: s(label),
                    detail: s(detail),
                    insert: s(insert),
                    kind: *kind,
                })
                .collect();
            u.set_suggestions(ModelRc::new(VecModel::from(rows)));
        });
        self.composing(text.is_empty()).await;
    }

    /// Puts a picked suggestion in place of the word being typed.
    fn pick_suggestion(&self, insert: String, user: String) {
        let new = {
            let mut st = self.st.lock().unwrap();
            let word = last_word(&st.draft).len();
            let keep = st.draft.len() - word;
            let mut new = st.draft[..keep].to_owned();
            new.push_str(&insert);
            new.push(' ');
            if let Ok(u) = OwnedUserId::try_from(user) {
                st.mentions.push((insert.clone(), u));
            }
            st.draft = new.clone();
            new
        };
        self.ui(move |u| {
            u.set_suggestions(ModelRc::default());
            u.set_draft(s(&new));
            u.set_cursor_at(new.len() as i32);
            u.set_cursor_request(u.get_cursor_request() + 1);
        });
    }

    /// Joined members of a room, fetched at most once a minute.
    async fn members(&self, key: &RoomKey, room: &matrix_sdk::Room) -> Vec<(OwnedUserId, String)> {
        if let Some((t, m)) = self.st.lock().unwrap().members_cache.get(key)
            && t.elapsed() < Duration::from_secs(60)
        {
            return m.clone();
        }
        let me = room.own_user_id().to_owned();
        let list: Vec<(OwnedUserId, String)> = room
            .members_no_sync(matrix_sdk::RoomMemberships::JOIN)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.user_id() != me)
            .map(|m| (m.user_id().to_owned(), m.display_name().unwrap_or(m.user_id().localpart()).to_owned()))
            .collect();
        self.st.lock().unwrap().members_cache.insert(key.clone(), (Instant::now(), list.clone()));
        list
    }

    /// The draft changed: tell the room we're typing, if that's turned on.
    async fn composing(&self, empty: bool) {
        if !self.settings.lock().unwrap().send_typing {
            return;
        }
        let Some((key, room)) = self.current_room().await else { return };
        // The server shows it for a few seconds; refresh at most every 3.
        let due = {
            let mut st = self.st.lock().unwrap();
            let fresh = st.typing_sent.as_ref().is_some_and(|(k, t)| *k == key && t.elapsed() < Duration::from_secs(3));
            if empty {
                st.typing_sent.take().is_some()
            } else if fresh {
                false
            } else {
                st.typing_sent = Some((key.clone(), Instant::now()));
                true
            }
        };
        if due && let Err(e) = room.typing_notice(!empty).await {
            tracing::debug!("typing notice failed: {e}");
        }
    }

    fn set_dev_mode(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.developer_mode = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_dev_mode(on);
        }
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    fn set_collapse_notices(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.collapse_notices = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_collapse_notices(on);
        }
    }

    fn set_quiet_counts(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.quiet_counts = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_quiet_counts(on);
        }
    }

    fn set_boxes_on_tap(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.boxes_on_tap = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_boxes_on_tap(on);
        }
    }

    fn set_utc_times(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.utc_times = on;
        self.save_settings();
        drop(prefs);
        UTC_TIMES.store(on, std::sync::atomic::Ordering::Relaxed);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_utc_times(on);
        }
        self.schedule_rooms();
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    fn set_show_hidden(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.show_hidden = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_show_hidden(on);
        }
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    /// Queues copying `account`'s room keys (for `rooms`, or every room)
    /// to its twins, both ways when `both`. Nothing unless Settings → Share
    /// room keys between twin accounts is on.
    async fn queue_twin_keys(&self, account: AccountId, rooms: Option<Vec<OwnedRoomId>>, both: bool) {
        if !self.settings.lock().unwrap().twin_keys {
            return;
        }
        for twin in whisker_core::twins::twins_of(&self.mgr, account).await {
            let pairs = if both { vec![(account, twin), (twin, account)] } else { vec![(account, twin)] };
            for pair in pairs {
                let start = {
                    let mut st = self.st.lock().unwrap();
                    let fresh = !st.twin_queue.contains_key(&pair);
                    let entry = st.twin_queue.entry(pair).or_insert_with(|| Some(HashSet::new()));
                    match (&rooms, entry.as_mut()) {
                        (Some(r), Some(set)) => set.extend(r.iter().cloned()),
                        _ => *entry = None,
                    }
                    fresh
                };
                if start {
                    let c = self.clone();
                    self.spawn(async move {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        let Some(rooms) = c.st.lock().unwrap().twin_queue.remove(&pair) else { return };
                        let rooms: Option<Vec<OwnedRoomId>> = rooms.map(|r| r.into_iter().collect());
                        match whisker_core::twins::copy_keys(&c.mgr, pair.0, pair.1, rooms.as_deref()).await {
                            // The keys arriving set off the usual redecrypting.
                            Ok((n, _)) if n > 0 => tracing::info!("copied {n} room keys to a twin account"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!("couldn't copy room keys to a twin account: {e:#}"),
                        }
                    });
                }
            }
        }
    }

    fn set_twin_keys(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.twin_keys = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_twin_keys(on);
        }
        // Turned on: everything they share, both ways.
        if on {
            let c = self.clone();
            self.spawn(async move {
                let synced: Vec<AccountId> = c.st.lock().unwrap().synced.iter().copied().collect();
                for a in synced {
                    c.queue_twin_keys(a, None, false).await;
                }
            });
        }
    }

    fn set_forward_as_is(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.forward_as_is = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_forward_as_is(on);
        }
    }

    fn set_forward_confirm(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.forward_confirm = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_forward_confirm(on);
        }
    }

    fn set_auto_update(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.auto_update = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_auto_update(on);
        }
        if on {
            let c = self.clone();
            self.spawn(async move { c.look_for_update(false).await });
        }
    }

    /// Shows where updating has got to on the Settings page. `version`: the
    /// newer Whisker that can be installed (empty: none), when that changed.
    fn show_update(&self, status: impl Into<String>, version: Option<String>, busy: bool) {
        let status = status.into();
        self.ui(move |u| {
            let p = u.global::<Prefs>();
            p.set_update_status(s(status));
            if let Some(v) = version {
                p.set_update_version(s(v));
            }
            p.set_update_busy(busy);
        });
    }

    /// "Check for updates" on the Settings page.
    async fn check_update(&self) {
        self.look_for_update(true).await;
    }

    /// "What's new" on the Settings page: this version's release notes,
    /// from GitHub (through an account's proxy, as updates are).
    async fn whats_new(&self) {
        let version = whisker_core::update::current();
        self.show_update(format!("Asking GitHub what's new in {version}…"), None, true);
        let proxy = self.mgr.any_proxy().await.map(|p| whisker_core::circuit::app(&p, "updates"));
        match whisker_core::update::notes(version, proxy.as_deref()).await {
            Ok(notes) => {
                let notes = if notes.is_empty() { "This version came without notes.".to_owned() } else { notes };
                let title = format!("WHAT'S NEW IN {version} (THIS VERSION)");
                self.ui(move |u| {
                    let p = u.global::<Prefs>();
                    p.set_update_notes(s(notes));
                    p.set_update_notes_title(s(title));
                });
                self.show_update("", None, false);
            }
            Err(e) => self.show_update(format!("Couldn't get the notes: {e:#}"), None, false),
        }
    }

    /// Asks whether there's a newer Whisker. `asked`: someone pressed the
    /// button, so every outcome is said; else only a newer one is, and it's
    /// installed when updating by itself is on (phones only say so:
    /// Android asks before installing anything).
    async fn look_for_update(&self, asked: bool) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static LOOKING: AtomicBool = AtomicBool::new(false);
        if LOOKING.swap(true, Ordering::SeqCst) {
            return;
        }
        if asked {
            self.show_update("Looking for a newer Whisker…", None, true);
        }
        let proxy = self.mgr.any_proxy().await.map(|p| whisker_core::circuit::app(&p, "updates"));
        let found = whisker_core::update::check(proxy.as_deref()).await;
        LOOKING.store(false, Ordering::SeqCst);
        match found {
            Ok(Some(update)) => {
                let (version, can) = (update.version.clone(), update.installable());
                let notes = update.notes.clone();
                let title = format!("WHAT'S NEW IN {version}");
                self.ui(move |u| {
                    let p = u.global::<Prefs>();
                    p.set_update_notes(s(notes));
                    p.set_update_notes_title(s(title));
                });
                self.st.lock().unwrap().update = Some(update);
                if !can {
                    return self.show_update(format!("Whisker {version} is out, but it can't be installed from here: get it from Whisker's releases page."), Some(String::new()), false);
                }
                self.show_update(format!("Whisker {version} is available."), Some(version.clone()), false);
                if asked {
                    return;
                }
                if cfg!(target_os = "android") {
                    self.status(format!("Whisker {version} is available: Settings → Updates."));
                } else if self.settings.lock().unwrap().auto_update {
                    self.install_update().await;
                }
            }
            Ok(None) if asked => self.show_update("This is the newest Whisker.", Some(String::new()), false),
            Ok(None) => {}
            Err(e) if asked => self.show_update(format!("Couldn't look for updates: {e:#}"), None, false),
            Err(e) => tracing::info!("couldn't look for updates: {e:#}"),
        }
    }

    /// Downloads the newer Whisker that was found, checks it's signed with
    /// Whisker's key, and installs it (Android: hands it to the installer).
    async fn install_update(&self) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static INSTALLING: AtomicBool = AtomicBool::new(false);
        let Some(update) = self.st.lock().unwrap().update.clone() else { return };
        if INSTALLING.swap(true, Ordering::SeqCst) {
            return;
        }
        let version = update.version.clone();
        self.show_update(format!("Downloading Whisker {version}…"), None, true);
        let proxy = self.mgr.any_proxy().await.map(|p| whisker_core::circuit::app(&p, "updates"));
        let progress = {
            let (c, version, size, last) = (self.clone(), version.clone(), update.size.filter(|s| *s > 0), AtomicU64::new(0));
            move |n: u64| {
                let Some(size) = size else { return };
                let pct = (n.saturating_mul(100) / size).min(100);
                if last.swap(pct, Ordering::Relaxed) != pct {
                    c.show_update(format!("Downloading Whisker {version}… {pct}%"), None, true);
                }
            }
        };
        #[cfg(not(target_os = "android"))]
        let done: Result<String, String> = async {
            let path = whisker_core::update::staging_path().map_err(|e| format!("{e:#}"))?;
            whisker_core::update::download(&update, proxy.as_deref(), &path, progress).await.map_err(|e| format!("{e:#}"))?;
            tokio::task::spawn_blocking(move || whisker_core::update::install(&path)).await.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"))?;
            Ok(format!("Whisker {version} is installed. Close Whisker and open it again to use it."))
        }
        .await;
        #[cfg(target_os = "android")]
        let done: Result<String, String> = async {
            let dir = droid::staging_dir().ok_or("Whisker's own folder can't be written to")?;
            let path = dir.join(format!("whisker-{version}.apk"));
            whisker_core::update::download(&update, proxy.as_deref(), &path, progress).await.map_err(|e| format!("{e:#}"))?;
            let saved = {
                let path = path.clone();
                tokio::task::spawn_blocking(move || droid::publish_to_downloads(&path, "application/vnd.android.package-archive")).await.map_err(|e| e.to_string())??
            };
            Ok(if droid::install(&saved) { format!("Android is asking to install Whisker {version}.") } else { format!("Whisker {version} is saved to {}: open it there to install it.", saved.shown) })
        }
        .await;
        INSTALLING.store(false, Ordering::SeqCst);
        match done {
            Ok(said) => {
                #[cfg(not(target_os = "android"))]
                {
                    self.st.lock().unwrap().update = None;
                }
                self.status(said.clone());
                self.show_update(said, Some(String::new()), false);
            }
            Err(e) => self.show_update(format!("Couldn't update: {e}"), None, false),
        }
    }

    fn set_typst(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.typst = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_typst(on);
        }
        // Messages with Typst in them show it typeset now (or plain again).
        if !on {
            self.st.lock().unwrap().link_cards.retain(|_, c| c.site != TYPST_CARD);
        }
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    fn set_allow_screenshots(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.allow_screenshots = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_allow_screenshots(on);
        }
        #[cfg(target_os = "android")]
        droid::allow_screenshots(on);
    }

    fn set_show_events(&self, on: bool) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.show_events = on;
        self.save_settings();
        drop(prefs);
        if let Some(u) = self.ui.upgrade() {
            u.global::<Prefs>().set_show_events(on);
        }
        let c = self.clone();
        self.spawn(async move { c.show_messages().await });
    }

    fn remove_message(&self, key: &RoomKey, id: &OwnedEventId) {
        self.forget_deleted(key, std::slice::from_ref(id));
        // The room list's preview may have been the deleted message.
        self.schedule_rooms();
        if self.current().as_ref() == Some(key) {
            let c = self.clone();
            self.spawn(async move {
                c.show_messages().await;
                c.show_thread().await;
            });
        }
    }

    /// Drops every copy of deleted messages: in the chat, its reactions,
    /// pictures and link cards, the file list, and quotes in replies to it
    /// (which then say it was deleted).
    fn forget_deleted(&self, key: &RoomKey, ids: &[OwnedEventId]) -> bool {
        if ids.is_empty() {
            return false;
        }
        let mut st = self.st.lock().unwrap();
        let mut changed = false;
        if let Some(list) = st.messages.get_mut(key) {
            let n = list.len();
            list.retain(|m| !ids.contains(&m.event_id));
            changed |= list.len() != n;
        }
        if let Some(list) = st.reactions.get_mut(key) {
            let n = list.len();
            list.retain(|r| !ids.contains(&r.event_id) && !ids.contains(&r.target));
            changed |= list.len() != n;
        }
        if let Some(list) = st.votes.get_mut(key) {
            let n = list.len();
            list.retain(|v| !ids.contains(&v.event_id) && !ids.contains(&v.poll));
            changed |= list.len() != n;
        }
        if let Some(f) = st.files.as_mut().filter(|f| &f.key == key) {
            f.items.retain(|m| !ids.contains(&m.event_id));
        }
        for id in ids {
            st.pictures.remove(id);
            st.animations.remove(id);
            st.link_cards.remove(id);
            st.reply_cache.insert(id.clone(), Some(("↪".to_owned(), "a deleted message".to_owned())));
        }
        changed
    }

    /// Works out a room's read receipts again soon (at most every half
    /// second), then redraws it.
    /// Looks up whether `account` verified each of `users` it hasn't
    /// checked yet (from the local crypto store, no network), and redraws
    /// when one turns out verified or changed.
    fn fetch_trust(&self, account: AccountId, users: impl Iterator<Item = OwnedUserId>) {
        let todo: Vec<OwnedUserId> = {
            let mut st = self.st.lock().unwrap();
            let mut todo: Vec<OwnedUserId> = users.filter(|u| !st.trust.contains_key(&(account, u.clone()))).collect();
            todo.sort();
            todo.dedup();
            for u in &todo {
                st.trust.insert((account, u.clone()), ui::Trust::Unknown);
            }
            todo
        };
        if todo.is_empty() {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            let Some(client) = c.mgr.client(account).await else { return };
            let mut changed = false;
            for user in todo {
                let t = match client.encryption().get_user_identity(&user).await {
                    Ok(Some(i)) if i.has_verification_violation() => ui::Trust::Changed,
                    Ok(Some(i)) if i.is_verified() => ui::Trust::Verified,
                    Ok(Some(_)) => ui::Trust::Unverified,
                    _ => ui::Trust::Unknown,
                };
                changed |= matches!(t, ui::Trust::Verified | ui::Trust::Changed);
                c.st.lock().unwrap().trust.insert((account, user), t);
            }
            if changed && c.current().is_some_and(|k| k.0 == account) {
                c.show_messages().await;
            }
        });
    }

    fn schedule_marks(&self, key: RoomKey) {
        if !self.st.lock().unwrap().marks_pending.insert(key.clone()) {
            return;
        }
        let c = self.clone();
        self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            c.st.lock().unwrap().marks_pending.remove(&key);
            c.refresh_marks(&key).await;
            if c.current().as_ref() == Some(&key) {
                c.show_messages().await;
            }
        });
    }

    async fn refresh_marks(&self, key: &RoomKey) {
        let Some(room) = self.mgr.client(key.0).await.and_then(|c| c.get_room(&key.1)) else { return };
        let marks = timeline::read_marks(&room).await;
        self.st.lock().unwrap().marks.insert(key.clone(), marks);
    }

    /// Redraws the thread panel, if a thread is open.
    async fn show_thread(&self) {
        let (Some(key), Some(root)) = (self.current(), self.st.lock().unwrap().thread.clone()) else { return };
        let rows = self.rows_for(&key, Some(&root)).await;
        self.fetch_avatars(key.0, rows.iter().filter_map(|r| r.item.sender_avatar.clone()));
        let items: Vec<HistoryItem> = rows.iter().map(|r| r.item.clone()).collect();
        self.fetch_pictures(&key, &items);
        let px = self.avatars.clone();
        let sigs: Vec<u64> = rows.iter().map(|r| ui::row_sig(r, &px)).collect();
        self.ui(move |_| {
            ui::with(|m| {
                let items = m.message_rows(&rows, &sigs, &px);
                ui::sync_rows(&m.thread, items, |a, b| a.id == b.id);
            });
        });
    }

    async fn open_thread(&self, root: OwnedEventId) {
        self.st.lock().unwrap().thread = Some(root);
        self.ui(|u| {
            ui::with(|m| m.thread.set_vec(Vec::new()));
            u.set_profile_open(false);
            u.set_room_info_open(false);
            u.set_thread_open(true);
        });
        self.show_thread().await;
    }

    /// Sends `text` into the open thread.
    async fn thread_send(&self, text: String) {
        let text = text.trim().to_owned();
        let (Some((key, room)), Some(root)) = (self.current_room().await, self.st.lock().unwrap().thread.clone()) else { return };
        if text.is_empty() {
            return;
        }
        let latest = self.rows_for(&key, Some(&root)).await.last().map(|r| r.item.event_id.clone()).unwrap_or_else(|| root.clone());
        // Hidden in the thread: "/hidden text", or anything in a thread
        // that starts with a hidden event (so the whole thread stays hidden).
        let root_hidden = self.find(&key, root.as_str()).is_some_and(|m| m.is_hidden_event());
        let asked = text.strip_prefix("/hidden ").map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned);
        if root_hidden || asked.is_some() {
            let text = asked.unwrap_or(text);
            self.ui(|u| u.set_stick_bottom(true));
            let shown = self.settings.lock().unwrap().show_hidden;
            match timeline::send_hidden(&room, &text, None, Some((&root, &latest))).await {
                Ok(_) if shown => self.status(""),
                Ok(_) => self.status("Sent as a hidden event: only apps that show hidden events see it (Settings → Show hidden events)."),
                Err(e) => self.status(format!("Couldn't send the hidden event: {e:#}")),
            }
            self.show_thread().await;
            return;
        }
        let me = room.own_user_id().to_owned();
        let account = self.mgr.accounts().await.into_iter().find(|a| a.id == key.0);
        // As the server's copy will show it: your name and picture in this
        // room (always saved here), else your account's. The account's could
        // still be loading, which left the name and picture blank until the
        // server's copy came.
        let mine = timeline::member_profile(&room, &me).await;
        let Ok(local) = OwnedEventId::try_from(format!("{}{}", timeline::LOCAL_ECHO, &whisker_core::vault::random_secret()[..12])) else { return };
        let item = HistoryItem {
            bot: false,
            event_id: local.clone(),
            sender: me,
            sender_name: mine.0.or_else(|| account.as_ref().and_then(|a| a.profile_name.clone())),
            sender_avatar: mine.1.or_else(|| account.and_then(|a| a.avatar)),
            body: text.clone(),
            ts: MilliSecondsSinceUnixEpoch::now(),
            reply_to: None,
            media: None,
            edited: false,
            notice: false,
            member: None,
            thread: Some(root.clone()),
            pills: Vec::new(),

            shield: None,
            details: Vec::new(),
            dev_only: false,
            poll: None,
        };
        self.merge(&key, vec![item]);
        self.show_thread().await;
        self.update_message(&key, &root);
        match timeline::send_in_thread(&room, &root, &latest, &text).await {
            Ok(real) => self.settle_echo(&key, &local, Some(real)).await,
            Err(e) => {
                self.settle_echo(&key, &local, None).await;
                self.status(format!("Not sent: {e:#}"));
            }
        }
        self.show_thread().await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn login(&self, hs: String, user: String, pass: String, tags: String, proxy: String, agent: bool, register: bool, token: String) {
        let Some(vault) = self.st.lock().unwrap().active_vault.clone() else { return };
        let (hs, user) = split_login(&hs, &user);
        // Sign-up steps only the person can do (a captcha, a page on the
        // server's site) are asked for in the dialog.
        let proxied = !proxy.trim().is_empty();
        let me = self.clone();
        let ask = move |step: whisker_core::SignupStep| -> std::pin::Pin<Box<dyn std::future::Future<Output = whisker_core::SignupAnswer> + Send>> {
            let me = me.clone();
            Box::pin(async move { me.ask_signup(step, proxied).await })
        };
        self.ui(|u| {
            u.set_busy(true);
            u.set_login_error(s(""));
        });
        let res = self
            .mgr
            .login(LoginRequest {
                vault: &vault,
                register,
                token: Some(token.trim()).filter(|t| !t.is_empty()),
                homeserver: hs.trim(),
                username: user.trim(),
                password: &pass,
                kind: if agent { AccountKind::Agent } else { AccountKind::Human },
                tags: split_tags(&tags).into_iter().collect::<BTreeSet<_>>(),
                proxy: Some(proxy.trim().to_owned()).filter(|p| !p.is_empty()),
                ask: Some(&ask),
            })
            .await;
        self.st.lock().unwrap().signup = None;
        self.ui(|u| u.set_signup_step(0));
        match res {
            Ok(id) => {
                self.ui(|u| {
                    u.set_busy(false);
                    u.set_show_login(false);
                });
                if agent {
                    self.open_settings(format!("ai:{id}")).await;
                } else {
                    self.st.lock().unwrap().account = Some(id);
                    self.refresh_accounts().await;
                }
            }
            Err(e) => {
                let m = format!("{e:#}");
                // Sentence case for the dialog.
                let m = m.chars().next().map(|c| c.to_uppercase().collect::<String>() + &m[c.len_utf8()..]).unwrap_or(m);
                self.ui(move |u| {
                    u.set_busy(false);
                    u.set_login_error(s(m));
                });
            }
        }
    }

    /// Shows a sign-up step in the dialog and waits for the person's answer.
    async fn ask_signup(&self, step: whisker_core::SignupStep, proxied: bool) -> whisker_core::SignupAnswer {
        use whisker_core::{SignupAnswer, SignupStep};
        let (kind, picture, stage, url, note) = match step {
            SignupStep::Captcha { image, retry } => {
                let Some(px) = tokio::task::spawn_blocking(move || decode(&image, 600, 240, false)).await.ok().flatten() else {
                    return SignupAnswer::Cancel;
                };
                (1, Some(px), String::new(), String::new(), retry.unwrap_or_default())
            }
            SignupStep::Fallback { stage, url, retry } => (2, None, stage, url, retry.unwrap_or_default()),
            // The documents, one a line; their links kept for Copy and Open.
            SignupStep::Terms { documents } => {
                let shown = documents.iter().map(|(name, url)| format!("{name}: {url}")).collect::<Vec<_>>().join("\n");
                let links = documents.into_iter().map(|d| d.1).collect::<Vec<_>>().join("\n");
                (3, None, shown, links, String::new())
            }
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.st.lock().unwrap().signup = Some((tx, url, proxied));
        self.ui(move |u| {
            if let Some(px) = picture {
                u.set_signup_picture(Image::from_rgba8(px));
            }
            u.set_signup_stage(s(stage));
            u.set_signup_note(s(note));
            u.set_signup_step(kind);
        });
        let answer = rx.await.unwrap_or(SignupAnswer::Cancel);
        self.ui(|u| {
            u.set_signup_step(0);
            u.set_signup_note(s(""));
        });
        answer
    }

    /// The dialog's answer to a sign-up step: 0 cancel, 1 the captcha's
    /// answer (`text`), 2 a new picture, 3 done on the server's page (or
    /// the terms agreed to), 4 copy that page's (or the terms') links, 5
    /// open them.
    fn signup_answer(&self, kind: i32, text: String) {
        use whisker_core::SignupAnswer;
        let mut st = self.st.lock().unwrap();
        if matches!(kind, 4 | 5) {
            let Some((_, url, proxied)) = st.signup.as_ref() else { return };
            let (url, proxied) = (url.clone(), *proxied);
            drop(st);
            if kind == 4 || proxied {
                let note = if proxied {
                    "Link copied, not opened: this account uses a proxy and your browser doesn't. Paste it into a browser that uses the same proxy (Tor Browser for Tor)."
                } else {
                    "Copied."
                };
                self.ui(move |u| {
                    u.invoke_copy_text(s(url));
                    u.set_signup_note(s(note));
                });
            } else {
                for link in url.lines() {
                    open_link(link);
                }
            }
            return;
        }
        let Some((tx, ..)) = st.signup.take() else { return };
        let _ = tx.send(match kind {
            1 => SignupAnswer::Text(text),
            2 => SignupAnswer::NewPicture,
            3 => SignupAnswer::Done,
            _ => SignupAnswer::Cancel,
        });
    }

    // ---- settings ----

    fn set_theme(&self, i: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.theme = Theme::from_index(i);
        self.save_settings();
    }

    fn set_auto_lock(&self, i: i32) {
        let mut prefs = self.settings.lock().unwrap();
        prefs.auto_lock_minutes = AUTO_LOCK_MINUTES.get(i as usize).copied().unwrap_or(0);
        self.save_settings();
    }

    /// Shows settings at page `id` ("general", "account:<id>", "ai:<id>").
    /// Settings → Spelling shows the open vault's own word list.
    async fn show_own_words(&self) {
        let Some(v) = self.spell_vault().await else { return };
        let text = self.st.lock().unwrap().own_words.get(&v).cloned().unwrap_or_default();
        self.ui(move |u| u.global::<Prefs>().set_writing_words(s(text)));
    }

    /// Its Save button.
    async fn save_own_words(&self, text: String) {
        let Some(v) = self.spell_vault().await else {
            return self.settings_msg("Unlock an account first.");
        };
        match self.mgr.set_extra(&v, writing::WORDS_KEY, &text).await {
            Ok(()) => {
                self.st.lock().unwrap().own_words.insert(v, text);
                self.settings_msg("Saved your words.");
            }
            Err(e) => self.settings_msg(format!("Couldn't save your words: {e:#}")),
        }
    }

    async fn open_settings(&self, id: String) {
        self.show_own_words().await;
        let id = if id.is_empty() { "general".to_owned() } else { id };
        let accounts = self.mgr.accounts().await;
        // (id, title, subtitle, section, robot, avatar): plain data, Slint structs are built on the UI thread.
        type NavData = (String, String, String, &'static str, bool, Option<OwnedMxcUri>);
        let mut nav: Vec<NavData> = vec![("general".into(), "General".into(), String::new(), "", false, None)];
        for (kind, prefix, section) in [(AccountKind::Human, "account", "ACCOUNTS"), (AccountKind::Agent, "ai", "AI")] {
            for a in accounts.iter().filter(|a| a.kind == kind) {
                nav.push((format!("{prefix}:{}", a.id), a.display_name.clone(), a.user_id.clone(), section, kind == AccountKind::Agent, a.avatar.clone()));
            }
        }

        // Plain data for the account page; the Slint struct is built on the UI thread.
        let mut account_data: Option<(AccountSummary, Option<String>, Option<String>)> = None;
        let vault_list = self.vault_list().await;
        let vault_names: Vec<SharedString> = vault_list.iter().map(|(_, n)| s(n)).collect();
        // This login (session): 2 verified, 1 not, 0 not signed in; and its device id.
        let mut session = (0, String::new());
        let mut identity = (false, false);
        let mut agent = AgentForm::default();
        let mut models: Vec<SharedString> = Vec::new();
        let mut image_models: Vec<SharedString> = Vec::new();
        let mut defaults = (String::new(), String::new());
        let mut detect = String::new();
        if let Some(rest) = id.strip_prefix("account:")
            && let Ok(aid) = rest.parse::<AccountId>()
            && let Some(a) = accounts.iter().find(|a| a.id == aid)
        {
            let (label, proxy) = self.mgr.details(aid).await.unwrap_or_default();
            if let Some(m) = &a.avatar {
                self.fetch_avatars(aid, [m.clone()]);
            }
            account_data = Some((a.clone(), label, proxy));
            if let Some(client) = self.mgr.client(aid).await {
                let verified = i32::from(whisker_core::verify::own_session(&client).await);
                session = (verified, client.device_id().map(|d| d.to_string()).unwrap_or_default());
                // What this device already knows, so the page opens at once;
                // asking the server (a keys query) happens after it's shown.
                let known = whisker_core::verify::known_identity(&client).await;
                identity = (known.unwrap_or(false), whisker_core::verify::recovery_on(&client));
                if known.is_none() {
                    let me = self.clone();
                    self.spawn(async move {
                        if whisker_core::verify::has_identity(&client).await {
                            let id = aid.to_string();
                            me.ui(move |u| {
                                let mut f = u.get_account_form();
                                if f.id.as_str() == id {
                                    f.has_identity = true;
                                    u.set_account_form(f);
                                }
                            });
                        }
                    });
                }
            }
        }
        if let Some(rest) = id.strip_prefix("ai:")
            && let Ok(aid) = rest.parse::<AccountId>()
            && let Some(a) = accounts.iter().find(|a| a.id == aid)
        {
            let cfgs = agents_in(&self.mgr, &a.vault).await;
            let cfg = cfgs.iter().find(|c| c.account == aid);
            *VISION.lock().unwrap() = None;
            agent = agent_form::to_form(aid, &a.display_name, cfg);
            // Opening the page again drops an import that wasn't saved.
            self.st.lock().unwrap().pending_cards.remove(&aid);
            // The card's picture is decoded after the page shows (it can be big).
            self.ui(|u| u.set_card_picture(Image::default()));
            let (me, vault) = (self.clone(), a.vault.clone());
            self.spawn(async move {
                let png = me.card_picture(&vault, aid).await;
                me.show_card_picture(png).await;
            });
            if let Some(d) = self.st.lock().unwrap().detected.get(&aid) {
                models = d.models.iter().map(s).collect();
                image_models = d.vision.iter().map(s).collect();
                defaults = (d.default_model.clone().unwrap_or_default(), d.default_vision.clone().unwrap_or_default());
                *VISION.lock().unwrap() = Some(d.vision.iter().cloned().collect());
                detect = format!("✓ {} · {} models", d.service, d.models.len());
            } else if let Some(c) = cfg
                && !c.api.url.is_empty()
            {
                // List the models in the background, so both pickers have them.
                detect = format!("✓ {}", c.api.service);
                let (me, url) = (self.clone(), c.api.url.clone());
                self.spawn(async move { me.detect_api(aid, url, String::new()).await });
            }
        }
        let px = self.avatars.clone();
        let general = id == "general";
        let shown_account = account_data.as_ref().map(|(a, _, _)| a.id);
        let acct_writing = shown_account.and_then(|a| self.st.lock().unwrap().writing.get(&a).cloned()).unwrap_or_default();
        self.ui(move |u| {
            let nav: Vec<NavItem> = ui::with(|m| {
                nav.iter()
                    .map(|(id, title, sub, section, robot, mxc)| {
                        let (initial, hue) = initial_hue(title);
                        NavItem {
                            id: s(id),
                            title: s(title),
                            subtitle: s(sub),
                            section: s(section),
                            initial,
                            hue,
                            avatar: m.avatar(mxc, &px),
                            robot: *robot,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
            u.set_nav(ModelRc::new(VecModel::from(nav)));
            u.set_nav_selected(s(&id));
            let account_form = match &account_data {
                Some((a, label, proxy)) => {
                    let (initial, hue) = initial_hue(&a.display_name);
                    AccountForm {
                        id: s(a.id.to_string()),
                        user_id: s(&a.user_id),
                        display_name: s(a.profile_name.clone().unwrap_or_default()),
                        initial,
                        hue,
                        avatar: ui::with(|m| m.avatar(&a.avatar, &px)).unwrap_or_default(),
                        is_agent: a.kind == AccountKind::Agent,
                        label: s(label.clone().unwrap_or_default()),
                        tags: s(a.tags.iter().cloned().collect::<Vec<_>>().join(", ")),
                        proxy: s(proxy.clone().unwrap_or_default()),
                        session_verified: session.0,
                        session_id: s(&session.1),
                        has_identity: identity.0,
                        recovery_on: identity.1,
                        recovery_key: s(""),
                        vault: vault_list.iter().position(|(v, _)| *v == a.vault).unwrap_or(0) as i32,
                        vaults: ModelRc::new(VecModel::from(vault_names.clone())),
                        style_mode: acct_writing.mode as i32,
                        style_lower: acct_writing.own.as_ref().is_some_and(|o| o.lowercase),
                        style_stop: acct_writing.own.as_ref().is_some_and(|o| o.full_stop),
                        style_uk: acct_writing.own.as_ref().is_some_and(|o| o.british),
                        style_nose: acct_writing.own.as_ref().is_some_and(|o| o.nose),
                        style_emoji: acct_writing.own.as_ref().is_some_and(|o| o.emoji),
                        style_ellipsis: acct_writing.own.as_ref().is_some_and(|o| o.ellipsis),
                        style_calm: acct_writing.own.as_ref().is_some_and(|o| o.calm),
                        style_all_lower: acct_writing.own.as_ref().is_some_and(|o| o.all_lower),
                        style_no_apostrophes: acct_writing.own.as_ref().is_some_and(|o| o.no_apostrophes),
                        style_loud: acct_writing.own.as_ref().is_some_and(|o| o.loud),
                        style_no_question: acct_writing.own.as_ref().is_some_and(|o| o.no_question),
                        style_furry: acct_writing.own.as_ref().is_some_and(|o| o.furry),
                        style_words: ModelRc::new(VecModel::from(style_words(acct_writing.own.as_ref()))),
                        style_rules: s(&acct_writing.words),
                    }
                }
                None => AccountForm::default(),
            };
            u.set_account_form(account_form);
            u.set_agent_form(agent);
            u.set_models(ModelRc::new(VecModel::from(models)));
            u.set_image_models(ModelRc::new(VecModel::from(image_models)));
            u.set_default_model(s(&defaults.0));
            u.set_default_image_model(s(&defaults.1));
            u.set_detect_status(s(detect));
            u.set_test_status(s(""));
            u.set_settings_message(s(""));
            u.set_screen(2);
        });
        if let Some(aid) = shown_account {
            self.load_devices(aid);
        }
        if general {
            self.show_media_cache_used().await;
        }
    }

    /// (account id, nickname, tags, proxy) from the account page.
    async fn save_account(&self, (id, label, tags, proxy): (String, String, String, String)) {
        let Ok(id) = id.parse::<AccountId>() else { return };
        let r = async {
            self.mgr.set_label(id, Some(label)).await?;
            self.mgr.set_tags(id, split_tags(&tags)).await?;
            self.mgr.set_proxy(id, Some(proxy)).await
        }
        .await;
        self.settings_msg(match r {
            Ok(()) => "Saved.".to_owned(),
            Err(e) => format!("{e:#}"),
        });
    }

    fn settings_account(&self) -> Option<AccountId> {
        let ui = self.ui.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = slint::invoke_from_event_loop(move || {
            let _ = tx.send(ui.upgrade().map(|u| u.get_nav_selected().to_string()));
        });
        let sel = rx.recv_timeout(Duration::from_secs(2)).ok().flatten()?;
        sel.split_once(':').and_then(|(_, id)| id.parse().ok())
    }

    async fn recover(&self, key: String) {
        let Some(id) = self.settings_account() else { return };
        self.settings_msg("Restoring keys…");
        let r = self.mgr.recover(id, &key).await;
        if r.is_ok() {
            // The recovery key also makes this session trust the account's
            // keys: the page says verified as soon as it does.
            let c = self.clone();
            self.spawn(async move { c.watch_own_verified(id).await });
        }
        self.settings_msg(match r {
            Ok(()) => "Keys restored, and this session is verified with them. Older encrypted messages will show when you reopen a room.".to_owned(),
            Err(e) => format!("Couldn't restore keys: {e:#}"),
        });
        let mut st = self.st.lock().unwrap();
        st.messages.retain(|(a, _), _| *a != id);
        st.older.retain(|(a, _), _| *a != id);
    }

    async fn logout(&self, id: String) {
        let Ok(a) = id.parse::<AccountId>() else { return };
        if let Some(h) = self.st.lock().unwrap().agents.remove(&a) {
            h.abort();
        }
        match self.mgr.logout(a).await {
            Ok(()) => {
                {
                    let mut st = self.st.lock().unwrap();
                    if st.account == Some(a) {
                        st.account = None;
                        st.room = None;
                    }
                }
                self.ui(|u| u.set_screen(1));
                self.refresh_accounts().await;
            }
            Err(e) => self.settings_msg(format!("{e:#}")),
        }
    }

    async fn vault_of(&self, id: AccountId) -> Option<VaultId> {
        self.mgr.accounts().await.into_iter().find(|a| a.id == id).map(|a| a.vault)
    }

    async fn detect_api(&self, account: AccountId, url: String, key: String) {
        self.ui(|u| u.set_detect_status(s("Connecting…")));
        // An empty key field means "use the saved one".
        let key = if key.trim().is_empty() {
            match self.vault_of(account).await {
                Some(v) => agents_in(&self.mgr, &v).await.into_iter().find(|c| c.account == account).and_then(|c| c.api.api_key),
                None => None,
            }
        } else {
            Some(key)
        };
        // Through the AI account's proxy, like its replies.
        let proxy = self.mgr.details(account).await.and_then(|d| d.1);
        match whisker_agent::detect_via(&url, key.as_deref(), proxy.as_deref()).await {
            Ok(d) => {
                let status = format!(
                    "✓ {} ({}) · {} models",
                    d.service,
                    if d.format == whisker_agent::ApiFormat::AnthropicMessages { "Anthropic-style" } else { "OpenAI-style" },
                    d.models.len()
                );
                let models: Vec<SharedString> = d.models.iter().map(s).collect();
                let vision: Vec<SharedString> = d.vision.iter().map(s).collect();
                *VISION.lock().unwrap() = Some(d.vision.iter().cloned().collect());
                let chat = d.default_model.clone().unwrap_or_default();
                let eyes = d.default_vision.clone().unwrap_or_default();
                self.st.lock().unwrap().detected.insert(account, d);
                self.ui(move |u| {
                    u.set_models(ModelRc::new(VecModel::from(models)));
                    u.set_image_models(ModelRc::new(VecModel::from(vision)));
                    u.set_default_model(s(chat));
                    u.set_default_image_model(s(eyes));
                    u.set_detect_status(s(status));
                });
            }
            Err(e) => {
                let m = format!("✗ {e:#}");
                self.ui(move |u| u.set_detect_status(s(m)));
            }
        }
    }

    async fn agent_config(&self, f: &AgentForm) -> Result<(AccountId, VaultId, whisker_agent::AgentConfig)> {
        let id: AccountId = f.account.parse()?;
        let vault = self.vault_of(id).await.ok_or_else(|| anyhow::anyhow!("that account is locked"))?;
        let old = agents_in(&self.mgr, &vault).await.into_iter().find(|c| c.account == id);
        let (detected, pending) = {
            let st = self.st.lock().unwrap();
            (st.detected.get(&id).cloned(), st.pending_cards.get(&id).cloned())
        };
        let base = match &pending {
            Some(p) => p.as_ref().map(|(c, _)| c.clone()),
            None => old.as_ref().and_then(|o| o.card.clone()),
        };
        let cfg = agent_form::from_form(id, f, old.as_ref(), detected.as_ref(), base.as_ref())?;
        Ok((id, vault, cfg))
    }

    async fn save_agent(&self, f: AgentForm) {
        let (id, vault, cfg) = match self.agent_config(&f).await {
            Ok(x) => x,
            Err(e) => return self.settings_msg(format!("{e:#}")),
        };
        let mut cfgs = agents_in(&self.mgr, &vault).await;
        cfgs.retain(|c| c.account != id);
        cfgs.push(cfg.clone());
        if let Err(e) = save_agents(&self.mgr, &vault, &cfgs).await {
            return self.settings_msg(format!("{e:#}"));
        }
        // A newly imported (or removed) card's picture.
        let pending = self.st.lock().unwrap().pending_cards.remove(&id);
        if let Some(p) = pending {
            let text = p.and_then(|(_, png)| png).map(|b| whisker_agent::card::encode_base64(&b)).unwrap_or_default();
            if let Err(e) = self.mgr.set_extra(&vault, &whisker_agent::card::picture_key(id), &text).await {
                tracing::warn!("couldn't save the card picture: {e:#}");
            }
        }
        if let Some(h) = self.st.lock().unwrap().agents.remove(&id) {
            h.abort();
        }
        let msg = if cfg.enabled {
            match whisker_agent::spawn(cfg.clone(), self.mgr.clone()) {
                Ok(h) => {
                    self.st.lock().unwrap().agents.insert(id, h);
                    "Saved. The AI is running."
                }
                Err(_) => "Saved, but the AI couldn't start.",
            }
        } else {
            "Saved. The AI is turned off."
        };
        // Pictures on, but nothing that can look at them.
        let blind = cfg.see_images && cfg.image_model.trim().is_empty() && {
            let st = self.st.lock().unwrap();
            match st.detected.get(&id) {
                Some(d) if !d.vision.is_empty() => !d.vision.contains(&cfg.api.model),
                _ => !whisker_agent::api::looks_vision(&cfg.api.model),
            }
        };
        if blind {
            self.settings_msg(format!(
                "{msg} But {} may not be able to see pictures: pick a Picture model under \"Let the AI see pictures\", or it will guess at them.",
                cfg.api.model
            ));
        } else {
            self.settings_msg(msg);
        }
        let name = f.name.to_string();
        let form = agent_form::to_form(id, &name, Some(&cfg));
        self.ui(move |u| u.set_agent_form(form));
    }

    /// The saved picture of `account`'s character card.
    async fn card_picture(&self, vault: &str, account: AccountId) -> Option<Vec<u8>> {
        let text: String = self.mgr.extra(vault, &whisker_agent::card::picture_key(account)).await?;
        whisker_agent::card::decode_base64(&text).ok().filter(|b| !b.is_empty())
    }

    async fn show_card_picture(&self, png: Option<Vec<u8>>) {
        // Decoding a big picture is slow: off the async workers.
        let px = tokio::task::spawn_blocking(move || png.and_then(|b| decode(&b, 512, 512, false))).await.ok().flatten();
        self.ui(move |u| u.set_card_picture(px.map(Image::from_rgba8).unwrap_or_default()));
    }

    /// Character card buttons on an AI's page: "import", "export-json",
    /// "export-png", "remove" and "use-profile" (the card's name and
    /// picture for the AI's account).
    async fn card_action(&self, action: String, f: AgentForm) {
        let Ok(id) = f.account.parse::<AccountId>() else { return };
        let Some(vault) = self.vault_of(id).await else { return self.settings_msg("That account is locked.") };
        let saved = agents_in(&self.mgr, &vault).await.into_iter().find(|c| c.account == id);
        let pending = self.st.lock().unwrap().pending_cards.get(&id).cloned();
        // The card and picture as they stand: imported, else saved.
        let (base, png) = match pending {
            Some(p) => p.map(|(c, png)| (Some(c), png)).unwrap_or_default(),
            None => (saved.as_ref().and_then(|c| c.card.clone()), self.card_picture(&vault, id).await),
        };
        match action.as_str() {
            "clear-memory" => {
                let running = self.st.lock().unwrap().agents.remove(&id);
                if let Some(h) = &running {
                    h.abort();
                    // Let a save that was under way finish before it's wiped.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let r = self.mgr.set_extra(&vault, &whisker_agent::memory::vault_key(id), &whisker_agent::memory::Memory::default()).await;
                if running.is_some()
                    && let Some(cfg) = saved.filter(|c| c.enabled)
                    && let Ok(h) = whisker_agent::spawn(cfg, self.mgr.clone())
                {
                    self.st.lock().unwrap().agents.insert(id, h);
                }
                self.settings_msg(match r {
                    Ok(()) => "Memory cleared: the AI starts fresh in every room.".to_owned(),
                    Err(e) => format!("Couldn't clear the memory: {e:#}"),
                });
            }
            "import" => {
                let Some(bytes) = pick_file("Import a character card", &["png", "json"]).await else { return };
                match whisker_agent::card::import(&bytes) {
                    Ok(imp) => {
                        let msg = format!(
                            "Imported {}{}. Check it below, then press Save.",
                            imp.card.name,
                            if imp.png.is_some() { " with its picture" } else { "" }
                        );
                        let form = f.clone().with_card(Some(&imp.card));
                        self.show_card_picture(imp.png.clone()).await;
                        self.st.lock().unwrap().pending_cards.insert(id, Some((imp.card, imp.png)));
                        self.ui(move |u| u.set_agent_form(form));
                        self.settings_msg(msg);
                    }
                    Err(e) => self.settings_msg(format!("Couldn't import that card: {e:#}")),
                }
            }
            "remove" => {
                self.st.lock().unwrap().pending_cards.insert(id, None);
                let form = f.clone().with_card(None);
                self.show_card_picture(None).await;
                self.ui(move |u| u.set_agent_form(form));
                self.settings_msg("Card removed. Press Save to keep it that way.");
            }
            "export-json" | "export-png" => {
                let card = match agent_form::card_from_form(&f, base.as_ref()) {
                    Ok(Some(c)) => c,
                    Ok(None) => return self.settings_msg("There's no card to export."),
                    Err(e) => return self.settings_msg(format!("{e:#}")),
                };
                let png_out = action == "export-png";
                let bytes = if png_out {
                    // Cards travel inside a picture: the card's own, or one picked now.
                    let picture = match png {
                        Some(p) => p,
                        None => {
                            let Some(raw) = pick_file("Choose a picture for the card", IMAGE_EXTS).await else { return };
                            match to_png(&raw) {
                                Some(p) => p,
                                None => return self.settings_msg("Couldn't read that picture."),
                            }
                        }
                    };
                    match card.to_png(&picture) {
                        Ok(b) => b,
                        Err(e) => return self.settings_msg(format!("Couldn't export: {e:#}")),
                    }
                } else {
                    serde_json::to_vec_pretty(&card.to_v3()).expect("cards serialize")
                };
                let name = format!("{}.{}", safe_file_name(&card.name), if png_out { "png" } else { "json" });
                let Some(path) = save_file_as("Export character card", name).await else { return };
                let r = match tokio::fs::write(&path, bytes).await {
                    Ok(()) => finish_save(&path, if png_out { "image/png" } else { "application/json" }).await,
                    Err(e) => Err(e.to_string()),
                };
                self.settings_msg(match r {
                    Ok(shown) => format!("Exported to {shown}"),
                    Err(e) => format!("Couldn't export: {e}"),
                });
            }
            "use-profile" => {
                let Some(client) = self.mgr.client(id).await else { return };
                let name = f.card_name.trim().to_owned();
                if name.is_empty() {
                    return self.settings_msg("The character needs a name first.");
                }
                self.settings_msg("Updating the AI's profile…");
                let mut r = whisker_core::rooms::set_display_name(&client, &name).await;
                if r.is_ok()
                    && let Some(p) = png
                {
                    r = whisker_core::rooms::set_avatar_data(&client, p).await;
                }
                match r {
                    Ok(()) => {
                        self.mgr.refresh_profile(id).await;
                        self.refresh_accounts().await;
                        self.settings_msg(format!("The AI's account is now called {name}."));
                    }
                    Err(e) => self.settings_msg(format!("Couldn't update the profile: {e:#}")),
                }
            }
            _ => {}
        }
    }

    /// Narrows the AI page's model list to names containing `q`.
    async fn filter_models(&self, q: String) {
        let Some(id) = self.settings_account() else { return };
        let q = q.trim().to_lowercase();
        // Nothing listed yet: leave whatever the page shows.
        let Some(all) = self.st.lock().unwrap().detected.get(&id).map(|d| d.models.clone()) else { return };
        // The exact name picked: show the whole list again.
        let models: Vec<SharedString> = if q.is_empty() || all.iter().any(|m| m.to_lowercase() == q) {
            all.iter().map(s).collect()
        } else {
            all.iter().filter(|m| m.to_lowercase().contains(&q)).map(s).collect()
        };
        self.ui(move |u| u.set_models(ModelRc::new(VecModel::from(models))));
    }

    async fn filter_image_models(&self, q: String) {
        let Some(id) = self.settings_account() else { return };
        let q = q.trim().to_lowercase();
        let Some(all) = self.st.lock().unwrap().detected.get(&id).map(|d| d.vision.clone()) else { return };
        let models: Vec<SharedString> = if q.is_empty() || all.iter().any(|m| m.to_lowercase() == q) {
            all.iter().map(s).collect()
        } else {
            all.iter().filter(|m| m.to_lowercase().contains(&q)).map(s).collect()
        };
        self.ui(move |u| u.set_image_models(ModelRc::new(VecModel::from(models))));
    }

    async fn test_agent(&self, f: AgentForm) {
        self.ui(|u| u.set_test_status(s("Asking the model…")));
        let msg = match self.agent_config(&f).await {
            Err(e) => format!("✗ {e:#}"),
            // Through the AI account's proxy, like its replies.
            Ok((_, _, cfg)) => match Llm::new(cfg.api.clone(), cfg.max_tokens.min(300), cfg.extra_params.clone(), self.mgr.details(cfg.account).await.and_then(|d| d.1).as_deref())
                .map(|l| l.with_venice(cfg.venice()))
            {
                Err(e) => format!("✗ {e:#}"),
                Ok(llm) => match tokio::time::timeout(Duration::from_secs(60), llm.test()).await {
                    Ok(Ok(reply)) => format!("✓ It works. The model said: “{}”", short_reply(&reply)),
                    Ok(Err(e)) => format!("✗ {e:#}"),
                    Err(_) => "✗ No answer after a minute. The model may be overloaded, or the address may be wrong.".into(),
                },
            },
        };
        self.ui(move |u| u.set_test_status(s(msg)));
    }

    async fn remove_agent(&self) {
        let Some(id) = self.settings_account() else { return };
        let Some(vault) = self.vault_of(id).await else { return };
        let mut cfgs = agents_in(&self.mgr, &vault).await;
        cfgs.retain(|c| c.account != id);
        if let Err(e) = save_agents(&self.mgr, &vault, &cfgs).await {
            return self.settings_msg(format!("{e:#}"));
        }
        if let Some(h) = self.st.lock().unwrap().agents.remove(&id) {
            h.abort();
        }
        self.open_settings(format!("ai:{id}")).await;
        self.settings_msg("AI setup removed. The account stays logged in.");
    }

    async fn change_passphrase(&self, old: String, new: String) {
        let keyed = self.st.lock().unwrap().keyfiles.get("new").is_some_and(|k| !k.is_empty());
        if new.chars().count() < 8 && !keyed {
            return self.settings_msg("Use at least 8 characters for the new passphrase (or keyfiles).");
        }
        let (old, new) = match (self.with_keyfiles("old", &old), self.with_keyfiles("new", &new)) {
            (Ok(o), Ok(n)) => (o, n),
            (Err(e), _) | (_, Err(e)) => return self.settings_msg(e),
        };
        let account = self.st.lock().unwrap().account;
        let vault = match account {
            Some(a) => self.vault_of(a).await,
            None => self.st.lock().unwrap().active_vault.clone(),
        };
        let Some(vault) = vault else { return self.settings_msg("Unlock a vault first.") };
        self.settings_msg(match self.mgr.change_passphrase(&vault, &old, &new).await {
            Ok(()) => "Passphrase changed.".to_owned(),
            Err(e) => format!("{e:#}"),
        });
    }

    /// `pass` with the keyfiles picked for `slot` (which are then
    /// forgotten), or why a keyfile couldn't be read.
    fn with_keyfiles(&self, slot: &str, pass: &str) -> Result<zeroize::Zeroizing<String>, String> {
        let files = self.st.lock().unwrap().keyfiles.remove(slot).unwrap_or_default();
        self.show_keyfiles();
        whisker_core::vault::with_keyfiles(pass, &files).map_err(|e| format!("Couldn't read a keyfile: {e}"))
    }

    /// Shows the keyfiles picked for each passphrase box (their names).
    fn show_keyfiles(&self) {
        let names = |k: &str| -> Vec<SharedString> {
            self.st.lock().unwrap().keyfiles.get(k).map(|l| l.iter().map(|p| s(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())).collect()).unwrap_or_default()
        };
        let all = [names("unlock"), names("hidden"), names("old"), names("new")];
        self.ui(move |u| {
            let [a, b, c, d] = all.clone();
            let k = u.global::<Keyfiles>();
            k.set_unlock(ModelRc::new(VecModel::from(a)));
            k.set_hidden(ModelRc::new(VecModel::from(b)));
            k.set_old(ModelRc::new(VecModel::from(c)));
            k.set_new(ModelRc::new(VecModel::from(d)));
        });
    }

    async fn add_keyfiles(&self, slot: String) {
        let picked = pick_paths("Pick keyfiles", &[], true).await;
        if picked.is_empty() {
            return;
        }
        {
            let mut st = self.st.lock().unwrap();
            let list = st.keyfiles.entry(slot).or_default();
            for p in picked {
                if !list.contains(&p) {
                    list.push(p);
                }
            }
        }
        self.show_keyfiles();
    }

    async fn clear_keyfiles(&self, slot: String) {
        self.st.lock().unwrap().keyfiles.remove(&slot);
        self.show_keyfiles();
    }

    /// Writes a new random keyfile where the user says.
    async fn make_keyfile(&self) {
        let Some(path) = save_file_as("Save the new keyfile", "whisker.key".to_owned()).await else { return };
        if let Err(e) = whisker_core::vault::make_keyfile(&path) {
            return self.keyfile_msg(format!("Couldn't write the keyfile: {e}"));
        }
        let msg = match finish_save(&path, "application/octet-stream").await {
            Ok(shown) => format!("Keyfile saved to {shown}. Add it with Keyfiles… Keep a copy somewhere safe: without it the vault won't open."),
            Err(e) => format!("Couldn't save the keyfile: {e}"),
        };
        self.keyfile_msg(msg);
    }

    /// Said where the keyfile was asked for: the unlock screen, or settings.
    fn keyfile_msg(&self, m: String) {
        self.ui(move |u| {
            if u.get_screen() == 0 {
                u.set_error(s(&m));
            } else {
                u.set_settings_message(s(&m));
            }
        });
    }

    /// Locks everything once the user has been idle for the chosen time.
    async fn auto_lock_loop(self) {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let minutes = self.settings.lock().unwrap().auto_lock_minutes;
            let idle = self.st.lock().unwrap().last_activity.map(|t| t.elapsed());
            if minutes > 0 && idle.is_some_and(|d| d >= Duration::from_secs(minutes * 60)) {
                self.lock().await;
            }
        }
    }

    /// Feeds live events from every account into the UI.
    async fn pump(self) {
        let mut rx = self.mgr.subscribe();
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    // Fell behind (a big catch-up sync on several accounts):
                    // what was skipped is fetched again, as after a gap.
                    tracing::warn!("{n} events skipped; fetching the open room again");
                    if let Some(key) = self.current() {
                        self.fill_gap(key);
                    }
                    self.refresh_rooms().await;
                    continue;
                }
                Err(_) => return,
            };
            let selected = |a: AccountId| self.st.lock().unwrap().account == Some(a);
            match ev {
                ClientEvent::AccountsChanged => self.refresh_accounts().await,
                // Its server moved and it carries on at the new address (a
                // new client): the room list comes from that one now.
                ClientEvent::Moved { account } => {
                    tracing::info!("account {account} follows its server to a new address");
                    self.refresh_accounts().await;
                    if selected(account) {
                        self.refresh_rooms().await;
                    }
                }
                ClientEvent::Synced { account } => {
                    self.st.lock().unwrap().counts_stale.insert(account);
                    // Back in touch: a "can't reach" from a moment ago is over,
                    // unless it's the account being looked at that's still out.
                    let still = {
                        let mut st = self.st.lock().unwrap();
                        st.offline.remove(&account);
                        st.account.is_some_and(|a| st.offline.contains(&a))
                    };
                    if !still {
                        self.ui(|u| {
                            if u.get_status() == OFFLINE {
                                u.set_status(s(""));
                            }
                        });
                    }
                    let first = self.st.lock().unwrap().synced.insert(account);
                    if first {
                        // Signed in (or unlocked): what it and its twins share, both ways.
                        self.queue_twin_keys(account, None, true).await;
                        self.refresh_accounts().await;
                        let c = self.clone();
                        tokio::spawn(async move {
                            c.mgr.fill_previews(account).await;
                            c.schedule_rooms();
                        });
                    } else if selected(account) {
                        self.schedule_rooms();
                    } else {
                        // Another account: only its count, a few times a minute at most.
                        let pending = std::mem::replace(&mut self.st.lock().unwrap().counts_pending, true);
                        if !pending {
                            let c = self.clone();
                            self.spawn(async move {
                                tokio::time::sleep(Duration::from_secs(3)).await;
                                c.st.lock().unwrap().counts_pending = false;
                                c.refresh_account_counts(None).await;
                            });
                        }
                    }
                }
                ClientEvent::Message { account, room_id, event_id, sender, sender_name, sender_avatar, body, origin_server_ts, reply_to, media, thread, pills, shield, poll, is_notice, .. } => {
                    {
                        let c = self.clone();
                        let (room_id, sender, name, body) = (room_id.clone(), sender.clone(), sender_name.clone(), body.clone());
                        self.spawn(async move { c.maybe_notify(account, room_id, sender, name, body, origin_server_ts).await });
                    }
                    let key = (account, room_id);
                    // New since the last sync, from someone else, in a room that
                    // isn't open: counts towards the room's badge.
                    let live = self.st.lock().unwrap().synced.contains(&account);
                    if live && self.current().as_ref() != Some(&key) && !self.st.lock().unwrap().own_ids.contains(sender.as_str()) {
                        self.st.lock().unwrap().fresh.entry(key.clone()).or_default().insert(event_id.clone());
                    }
                    let item = HistoryItem { event_id, sender, sender_name, sender_avatar, body, ts: origin_server_ts, reply_to, media: media.map(|m| *m), edited: false, notice: false, member: None, thread: thread.clone(), pills, shield, details: Vec::new(), dev_only: false, poll, bot: is_notice };
                    // Kept for every room, so opening one shows something at once
                    // (its history still loads on first open).
                    self.merge(&key, vec![item]);
                    {
                        if self.current().as_ref() == Some(&key) {
                            self.st.lock().unwrap().fresh.remove(&key);
                            // A thread reply updates its thread, not the timeline's end.
                            match &thread {
                                Some(root) => self.update_message(&key, root),
                                None => self.append_last(&key).await,
                            }
                            let c = self.clone();
                            let k = key.clone();
                            self.spawn(async move { c.mark_read(&k).await });
                        }
                    }
                    if selected(account) {
                        self.schedule_rooms();
                    }
                }
                ClientEvent::Gap { account, room_id, joined } => {
                    let key = (account, room_id);
                    // What's cached may have a hole before the newest: the
                    // history is fetched afresh (now if the room is open, or
                    // just joined, for its place in the room list; otherwise
                    // when it's next opened).
                    self.st.lock().unwrap().older.remove(&key);
                    // Just joined: a twin may have the keys for what was said before.
                    if joined {
                        for twin in whisker_core::twins::twins_of(&self.mgr, key.0).await {
                            self.queue_twin_keys(twin, Some(vec![key.1.clone()]), false).await;
                        }
                    }
                    if self.current().as_ref() == Some(&key) || joined {
                        self.fill_gap(key);
                    }
                }
                ClientEvent::Notice { account, room_id, item } => {
                    let key = (account, room_id);
                    if self.st.lock().unwrap().older.contains_key(&key) {
                        self.merge(&key, vec![*item]);
                        if self.current().as_ref() == Some(&key) && { let p = self.settings.lock().unwrap(); p.show_events || p.developer_mode || p.show_hidden } {
                            self.append_last(&key).await;
                        }
                    }
                }
                ClientEvent::Typing { account, room_id, users } => {
                    let key = (account, room_id);
                    self.st.lock().unwrap().typing.insert(key.clone(), users);
                    if self.current().as_ref() == Some(&key) {
                        self.show_typing(&key).await;
                    }
                }
                ClientEvent::RoomKeys { account, rooms } => {
                    self.queue_twin_keys(account, Some(rooms.clone()), false).await;
                    for room_id in rooms {
                        self.redecrypt((account, room_id));
                    }
                }
                ClientEvent::Receipts { account, room_id } => {
                    let key = (account, room_id);
                    if self.current().as_ref() == Some(&key) {
                        self.schedule_marks(key);
                    }
                }
                ClientEvent::Edited { account, room_id, target, sender, body } => {
                    let key = (account, room_id);
                    let found = {
                        let mut st = self.st.lock().unwrap();
                        // Only the message's own sender can edit it.
                        st.messages.get_mut(&key).and_then(|l| l.iter_mut().find(|m| m.event_id == target && m.sender == sender)).map(|m| {
                            m.body = body;
                            m.edited = true;
                        })
                    };
                    if found.is_some() {
                        self.update_message(&key, &target);
                    }
                }
                ClientEvent::Reaction { account, room_id, reaction } => {
                    let key = (account, room_id);
                    if self.st.lock().unwrap().older.contains_key(&key) {
                        let target = reaction.target.clone();
                        self.merge_reactions(&key, vec![reaction]);
                        self.update_message(&key, &target);
                    }
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                ClientEvent::Call { account, room_id, sender, said, ts } => {
                    let c = self.clone();
                    self.spawn(async move { c.call_said(account, room_id, sender, said, ts).await });
                }
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                ClientEvent::Call { .. } => {}
                ClientEvent::Vote { account, room_id, vote } => {
                    let key = (account, room_id);
                    if self.st.lock().unwrap().older.contains_key(&key) {
                        let poll = vote.poll.clone();
                        self.merge_votes(&key, vec![vote]);
                        self.update_message(&key, &poll);
                    }
                }
                ClientEvent::Redacted { account, room_id, target } => {
                    let key = (account, room_id);
                    // A vote taken back by deleting it.
                    let unvoted = {
                        let mut st = self.st.lock().unwrap();
                        let list = st.votes.entry(key.clone()).or_default();
                        let hit = list.iter().find(|v| v.event_id == target).map(|v| v.poll.clone());
                        list.retain(|v| v.event_id != target);
                        hit
                    };
                    if let Some(poll) = unvoted {
                        self.update_message(&key, &poll);
                        continue;
                    }
                    // A taken-back reaction, or a deleted message.
                    let unreacted = {
                        let mut st = self.st.lock().unwrap();
                        let list = st.reactions.entry(key.clone()).or_default();
                        let hit = list.iter().find(|r| r.event_id == target).map(|r| r.target.clone());
                        list.retain(|r| r.event_id != target);
                        hit
                    };
                    match unreacted {
                        Some(message) => self.update_message(&key, &message),
                        None => self.remove_message(&key, &target),
                    }
                }
                ClientEvent::Identities { account, users } => {
                    // Looked up again as their messages are next drawn.
                    let had = {
                        let mut st = self.st.lock().unwrap();
                        users.iter().fold(false, |had, u| st.trust.remove(&(account, u.clone())).is_some() || had)
                    };
                    if had && self.current().is_some_and(|k| k.0 == account) {
                        let c = self.clone();
                        self.spawn(async move { c.show_messages().await });
                    }
                }
                ClientEvent::Verification { account, user, flow_id, state } => {
                    let c = self.clone();
                    self.spawn(async move { c.on_verification(account, user, flow_id, state).await });
                }
                ClientEvent::AccountError { account, message } => {
                    let message = tidy_error(&message);
                    if message == OFFLINE {
                        // Said only for the account being looked at: another
                        // account's server (or proxy) being out of reach kept
                        // putting it back while this one worked fine.
                        self.st.lock().unwrap().offline.insert(account);
                        if selected(account) {
                            self.status(message);
                        }
                    } else {
                        self.status(message);
                    }
                }
            }
        }
    }
}

/// Leaves out "X joined" lines for people already in the room. Some servers
/// don't say what a member event replaced, so every name or picture change
/// would otherwise read as another join.
/// Which of a room's rows to build (see `Ctl::rows_sel`).
#[derive(Clone, Copy)]
enum Rows<'a> {
    All,
    /// The newest n.
    Tail(usize),
    /// Only this message's.
    One(&'a OwnedEventId),
}

fn drop_repeat_joins(msgs: &mut Vec<HistoryItem>) {
    let mut joined: HashMap<OwnedUserId, bool> = HashMap::new();
    msgs.retain(|m| match &m.member {
        Some(c) => {
            let repeat = c.guessed && joined.get(&c.user) == Some(&true);
            joined.insert(c.user.clone(), c.joined);
            !repeat
        }
        None => {
            if !m.notice {
                joined.entry(m.sender.clone()).or_insert(true);
            }
            true
        }
    });
}

/// A model's test reply, fit for one status line: without "thinking"
/// sections, on one line, at most 300 characters.
fn short_reply(reply: &str) -> String {
    let mut text = reply.to_owned();
    while let (Some(a), Some(b)) = (text.find("<think>"), text.find("</think>")) {
        if b < a {
            break;
        }
        text.replace_range(a..b + "</think>".len(), "");
    }
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match one_line.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &one_line[..i]),
        None => one_line,
    }
}

/// Members matching a half-typed `@name`, closest first: display name
/// starting with it, then a word of it, then the user id, then anywhere.
fn best_members(members: &[(OwnedUserId, String)], q: &str) -> Vec<(OwnedUserId, String)> {
    let q = q.to_lowercase();
    let mut scored: Vec<(u8, usize, &(OwnedUserId, String))> = members
        .iter()
        .filter_map(|m| {
            let name = m.1.to_lowercase();
            let local = m.0.localpart().to_lowercase();
            let score = if name.starts_with(&q) {
                0
            } else if name.split_whitespace().any(|w| w.starts_with(&q)) {
                1
            } else if local.starts_with(&q) {
                2
            } else if name.contains(&q) || local.contains(&q) {
                3
            } else {
                return None;
            };
            Some((score, name.chars().count(), m))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then_with(|| a.2.1.cmp(&b.2.1)));
    scored.into_iter().map(|(_, _, m)| m.clone()).collect()
}

/// The word at the end of `text` (what's being typed).
fn last_word(text: &str) -> &str {
    let start = text.rfind(char::is_whitespace).map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8));
    &text[start..]
}

/// Our own Matrix name (localpart), for spotting mentions.
fn sender_of_me(client: &matrix_sdk::Client) -> String {
    client.user_id().map(|u| u.localpart().to_owned()).unwrap_or_default()
}

/// Picture files offered when choosing a picture.
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif"];

/// Asks which files to open (with `multi`, any number; else one), showing
/// files with these extensions (any, when empty). Empty when cancelled. On
/// Android it's Whisker's own list (see `picker`).
async fn pick_paths(title: &'static str, exts: &'static [&'static str], multi: bool) -> Vec<PathBuf> {
    #[cfg(not(target_os = "android"))]
    {
        tokio::task::spawn_blocking(move || {
            let mut d = rfd::FileDialog::new().set_title(title);
            if !exts.is_empty() {
                d = d.add_filter("Files", exts);
            }
            if multi { d.pick_files().unwrap_or_default() } else { d.pick_file().into_iter().collect() }
        })
        .await
        .unwrap_or_default()
    }
    #[cfg(target_os = "android")]
    {
        picker::pick(title, exts, multi).await
    }
}

/// Reads a file the user picks.
async fn pick_file(title: &'static str, exts: &'static [&'static str]) -> Option<Vec<u8>> {
    let path = pick_paths(title, exts, false).await.into_iter().next()?;
    let r = whisker_core::memfiles::read(&path).await.ok();
    release_pending(vec![path]);
    r
}

/// Lets go of files that were waiting to be sent: those picked from
/// another app are kept in memory until then (see `droid::pick_from_apps`).
fn release_pending(files: Vec<PathBuf>) {
    #[cfg(target_os = "android")]
    droid::release_picked(&files);
    let _ = files;
}

/// Asks which file to open.
async fn pick_path(title: &'static str) -> Option<PathBuf> {
    pick_paths(title, &[], false).await.into_iter().next()
}

/// Asks where to save a file. Write it there, then call [`finish_save`].
///
/// On Android the file is written to Whisker's own folder first, and
/// [`finish_save`] asks where it goes (Android's own "save to" screen) and
/// moves it there.
async fn save_file_as(title: &'static str, name: String) -> Option<PathBuf> {
    #[cfg(not(target_os = "android"))]
    {
        tokio::task::spawn_blocking(move || rfd::FileDialog::new().set_title(title).set_file_name(name).save_file()).await.ok().flatten()
    }
    #[cfg(target_os = "android")]
    {
        let _ = title;
        let name = name.replace(['/', '\\'], "_");
        let name = if name.trim().is_empty() { "file".to_owned() } else { name };
        let dir = droid::staging_dir()?.join(&whisker_core::vault::random_secret()[..12]);
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir.join(name))
    }
}

/// Finishes saving what was written to [`save_file_as`]'s path: where it
/// is now, for people. On Android it asks where, and moves it there.
#[cfg(not(target_os = "android"))]
async fn finish_save(path: &std::path::Path, _mime: &str) -> Result<String, String> {
    Ok(path.display().to_string())
}

#[cfg(target_os = "android")]
async fn finish_save(path: &std::path::Path, mime: &str) -> Result<String, String> {
    saved_android(path, mime).await.map(|s| s.shown)
}

#[cfg(target_os = "android")]
async fn saved_android(path: &std::path::Path, mime: &str) -> Result<droid::Saved, String> {
    let (path, mime) = (path.to_owned(), mime.to_owned());
    tokio::task::spawn_blocking(move || {
        let r = droid::publish(&path, &mime);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        r
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

/// Any picture, as PNG bytes.
fn to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// Puts the upload settings on the Settings page.
fn show_upload_prefs(p: &Prefs, u: &whisker_core::upload::UploadOptions) {
    use whisker_core::upload::{Convert, ThumbFormat};
    p.set_up_strip(u.strip_metadata);
    p.set_up_hash(u.hash_names);
    p.set_up_convert(match u.convert {
        Convert::Keep => 0,
        Convert::Jpeg => 1,
        Convert::Png => 2,
    });
    p.set_up_quality(i32::from(u.quality));
    p.set_up_thumbs(u.thumbnails);
    p.set_up_thumb_format(i32::from(u.thumb_format == ThumbFormat::Png));
    p.set_up_thumb_quality(i32::from(u.thumb_quality));
    p.set_up_encrypt(u.always_encrypt);
}

/// Files uploading at the same time.
const UPLOADS_AT_ONCE: usize = 3;
/// How many of a chat's newest messages are put back in order as new ones come.
const ORDER_TAIL: usize = 20;
/// The most MB of files uploading at once (see `send_files`).
const UPLOAD_MB_AT_ONCE: u64 = 150;

/// Picked files on their way, for the status line.
#[derive(Default)]
struct Uploads {
    total: usize,
    done: usize,
    /// Uploading now: (name, percent sent), by place in the list.
    active: std::collections::BTreeMap<usize, (String, u8)>,
}

impl Uploads {
    fn line(&self) -> String {
        let now: Vec<String> = self
            .active
            .values()
            // All of it sent: the server is still taking it in (and the
            // message goes after), which can take a while for a big file.
            .map(|(n, p)| if *p >= 100 { format!("{n}: the server is saving it") } else { format!("{n} {p}%") })
            .collect();
        match (self.total, now.is_empty()) {
            (1, false) => format!("Uploading {}…", now[0]),
            (_, false) => format!(
                "Uploading {} of {} files… {}",
                (self.done + 1).min(self.total),
                self.total,
                now.join(", ")
            ),
            _ => format!(
                "Sending {} of {} files…",
                (self.done + 1).min(self.total),
                self.total
            ),
        }
    }
}

/// A name usable as a file name everywhere.
fn safe_file_name(name: &str) -> String {
    let n: String = name.chars().map(|c| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' }).collect();
    let n = n.trim();
    if n.is_empty() { "character".into() } else { n.chars().take(60).collect() }
}

/// Emoji in rows of eight, for the picker grid.
fn emoji_rows(list: &[&str]) -> ModelRc<EmojiRow> {
    let rows: Vec<EmojiRow> = list
        .chunks(8)
        .map(|c| EmojiRow { items: ModelRc::new(VecModel::from(c.iter().map(|e| EmojiCell { symbol: s(e), picture: ui::emoji_image(e) }).collect::<Vec<_>>())) })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// Shown while syncing fails to connect; cleared by the next sync that works.
/// The server isn't answering: Whisker keeps trying, and checks whether it
/// has moved to a new address (see `whisker_core::moves`).
const OFFLINE: &str = "Reconnecting…";

/// Background errors, shortened for the status line: network errors quote
/// the whole request URL (access filters and all), which says nothing useful.
fn tidy_error(message: &str) -> String {
    let mut m = message.to_owned();
    while let Some(start) = m.find(" for url (") {
        let end = m[start..].find(')').map_or(m.len(), |e| start + e + 1);
        m.replace_range(start..end, "");
    }
    if m.starts_with("error sending request") {
        return OFFLINE.to_owned();
    }
    m
}

/// Servers offered first when signing in or creating an account.
const SUGGESTED_SERVERS: &[&str] = &["anoncat.gleeze.com"];

/// A full address typed as the username (`@name:server`) picks its own
/// server, unless the server was given as an exact address (`http://…` or
/// with a port: a local or test server the address's name doesn't lead to);
/// otherwise the username's `@` is dropped and `hs` is used.
fn split_login(hs: &str, user: &str) -> (String, String) {
    let user = user.trim();
    let hs = hs.trim();
    let exact = hs.contains("://") || hs.rsplit_once(':').is_some_and(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()));
    match user.strip_prefix('@').unwrap_or(user).split_once(':') {
        Some((name, _)) if exact => (hs.to_owned(), name.to_owned()),
        Some((name, server)) if !server.is_empty() => (server.to_owned(), name.to_owned()),
        _ => (hs.to_owned(), user.trim_start_matches('@').to_owned()),
    }
}

pub fn run(data_dir: PathBuf) -> Result<()> {
    whisker_core::update::clean_up();
    // Before any secret is in memory: no core dumps.
    whisker_core::harden_process();
    let rt = tokio::runtime::Runtime::new()?;
    let ui = AppWindow::new()?;
    #[cfg(target_os = "android")]
    native_box::install(&ui);
    // On Linux the running stores (decrypted) belong in RAM. Without a RAM
    // folder they'd silently be on the disk: say so.
    #[cfg(all(unix, not(target_os = "android")))]
    if whisker_core::stores::runtime_root(&data_dir) == data_dir.join("run") {
        ui.set_status(s(
            "No RAM folder ($XDG_RUNTIME_DIR or /dev/shm) is usable, so while unlocked your decrypted messages and keys are kept on the disk. They're overwritten when you lock.",
        ));
    }
    #[cfg(not(target_os = "android"))]
    select::install(&ui);
    #[cfg(target_os = "android")]
    picker::install(&ui);
    ui::install(&ui);
    let mgr = AccountManager::new(data_dir);
    ui.set_first_run(mgr.is_empty());

    let prefs = AppSettings::load(mgr.data_dir());
    ui.set_theme(prefs.theme.index());
    ui.set_auto_lock(prefs.auto_lock_index());
    ui.set_encryption_summary(ENCRYPTION_SUMMARY.into());
    #[cfg(target_os = "android")]
    ui.global::<Prefs>().set_touch(true);
    #[cfg(target_os = "android")]
    ui.on_to_background(droid::to_background);
    ui.global::<Prefs>().set_show_events(prefs.show_events);
    ui.global::<Prefs>().set_show_hidden(prefs.show_hidden);
    ui.global::<Prefs>().set_collapse_notices(prefs.collapse_notices);
    ui.global::<Prefs>().set_boxes_on_tap(prefs.boxes_on_tap);
    ui.global::<Prefs>().set_quiet_counts(prefs.quiet_counts);
    ui.global::<Prefs>().set_allow_screenshots(prefs.allow_screenshots);
    ui.global::<Prefs>().set_utc_times(prefs.utc_times);
    UTC_TIMES.store(prefs.utc_times, std::sync::atomic::Ordering::Relaxed);
    ui.global::<Prefs>().set_typst(prefs.typst);
    ui.global::<Prefs>().set_forward_as_is(prefs.forward_as_is);
    ui.global::<Prefs>().set_forward_confirm(prefs.forward_confirm);
    ui.global::<Prefs>().set_twin_keys(prefs.twin_keys);
    ui.global::<Prefs>().set_auto_update(prefs.auto_update);
    ui.global::<Prefs>().set_app_version(s(whisker_core::update::current()));
    // Whisker's own picture, for the screen that asks for the passphrase.
    if let Some(logo) = decode(include_bytes!("../assets/icon.png"), 192, 192, false) {
        ui.global::<Prefs>().set_logo(Image::from_rgba8(logo));
    }
    #[cfg(target_os = "android")]
    droid::allow_screenshots(prefs.allow_screenshots);
    ui.global::<Prefs>().set_dev_mode(prefs.developer_mode);
    ui.global::<Prefs>().set_notify_level(prefs.notify_level);
    ui.global::<Prefs>().set_key_sharing(prefs.key_sharing.clamp(0, 2));
    ui.global::<Prefs>().set_link_previews(prefs.link_previews.clamp(0, 2));
    ui.global::<Player>().set_volume(prefs.volume.clamp(1, 100));
    ui.set_rooms_hidden(prefs.rooms_hidden);
    ui::VOLUME.store(prefs.volume.clamp(1, 100) as u32, std::sync::atomic::Ordering::Relaxed);
    mgr.set_key_sharing(prefs.key_sharing.clamp(0, 2) as u8);
    ui.global::<Prefs>().set_media_cache_mb(prefs.media_cache_mb.clamp(20, 4000));
    mgr.set_media_cache_limit(prefs.media_cache_mb.clamp(20, 4000) as u64 * 1024 * 1024);
    ui.global::<Prefs>().set_media_in_vault(prefs.media_in_vault);
    mgr.set_media_in_vault(prefs.media_in_vault);
    ui.global::<Prefs>().set_send_typing(prefs.send_typing);
    ui.global::<Prefs>().set_send_reads(prefs.send_reads);
    #[cfg(target_os = "android")]
    picker::set_choice(prefs.picker_grid);
    mgr.set_reads_to_everyone(prefs.send_reads);
    ui.global::<Prefs>().set_voice_messages(prefs.voice_messages);
    ui.global::<Prefs>().set_voice_calls(prefs.voice_calls && voice::available());
    ui.global::<Prefs>().set_change_voice(prefs.change_voice);
    ui.global::<Prefs>().set_large_videos(prefs.large_videos);
    ui::LARGE_VIDEOS.store(prefs.large_videos, std::sync::atomic::Ordering::Relaxed);
    ui.set_voice_available(voice::available());
    ui.global::<Prefs>().set_spell_check(prefs.spell_check);
    ui.global::<Prefs>().set_light_fixes(prefs.light_fixes);
    ui.global::<Prefs>().set_unify_writing(prefs.unify_writing);
    spell_marks::set_on(&ui, prefs.spell_check);
    ui.global::<Prefs>().set_link_posters(prefs.link_posters);
    ui.global::<Prefs>().set_security_notes(prefs.security_notes);
    ui.global::<Prefs>()
        .set_ask_file_servers(prefs.ask_file_servers);
    show_upload_prefs(&ui.global::<Prefs>(), &prefs.upload);
    whisker_core::media_fetch::set_ask_file_servers(prefs.ask_file_servers);
    ui.global::<Prefs>().set_ask_room_servers(prefs.ask_room_servers);
    whisker_core::media_fetch::set_ask_room_servers(prefs.ask_room_servers);
    ui.global::<Prefs>()
        .set_clear_command(s(&prefs.clear_command));
    ui.global::<Prefs>().set_invidious(s(&prefs.invidious));
    ui.global::<Prefs>().set_youtube_here(!prefs.invidious.trim().is_empty() && whisker_core::link_preview::invidious_base(&prefs.invidious).is_ok());
    autocorrect::warm();
    ui.global::<ModelInfo>().on_sees(|model, _| {
        let model = model.trim();
        match VISION.lock().unwrap().as_ref() {
            Some(_) if model.is_empty() => 0,
            Some(seeing) if seeing.contains(model) => 1,
            Some(_) => 2,
            None => 0,
        }
    });
    ui.global::<TextTools>().on_bytes(|text| text.len() as i32);
    ui.global::<TextTools>().on_slice(|text, a, b| {
        let (a, b) = (a.clamp(0, text.len() as i32) as usize, b.clamp(0, text.len() as i32) as usize);
        let (from, to) = (a.min(b), a.max(b));
        text.get(from..to).map(s).unwrap_or_default()
    });
    apply_menu(&ui, &prefs.menu_hidden);
    let servers: Vec<SharedString> = SUGGESTED_SERVERS.iter().map(s).chain([s("Other server…")]).collect();
    ui.set_login_servers(slint::ModelRc::new(slint::VecModel::from(servers)));

    let ctl = Ctl {
        rt: rt.handle().clone(),
        mgr,
        ui: ui.as_weak(),
        st: Arc::default(),
        settings: Arc::new(Mutex::new(prefs)),
        saving: Arc::default(),
        avatars: Arc::default(),
        avatar_tries: Arc::default(),
        loading: Arc::default(),
        locks: Arc::default(),
        cancel: Arc::default(),
        downloading: Arc::default(),
        upload_stop: Arc::default(),
        upload_cancel: Arc::default(),
        uploading: Arc::default(),
    };

    // Runs `method` on the tokio runtime with the callback's arguments.
    macro_rules! on {
        ($setter:ident, |$($a:ident),*| $method:ident) => {{
            let c = ctl.clone();
            ui.$setter(move |$($a),*| {
                let c2 = c.clone();
                $(let $a = $a.to_owned();)*
                c.spawn(async move { c2.$method($($a.into()),*).await });
            });
        }};
        ($setter:ident, $method:ident) => {{
            let c = ctl.clone();
            ui.$setter(move || {
                let c2 = c.clone();
                c.spawn(async move { c2.$method().await });
            });
        }};
    }
    on!(on_unlock, |p| unlock);
    on!(on_share_pick_account, |id| share_pick_account);
    on!(on_space_join, |id| space_join);
    on!(on_space_preview, |id| space_preview);
    on!(on_explore_preview, |id| explore_preview);
    on!(on_preview_join, preview_join);
    on!(on_preview_close, preview_close);
    on!(on_share_search, |q| share_search);
    on!(on_share_to, |id| share_to);
    {
        let c = ctl.clone();
        ui.on_share_back(move || c.share_back());
        let c = ctl.clone();
        ui.on_share_cancel(move || c.share_cancel());
    }
    // A newer build opened: close (locking everything) so it takes over.
    share::listen(ctl.mgr.data_dir(), || {
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
    {
        let c = ctl.clone();
        share::on_share(move |items| c.receive_share(items));
        #[cfg(not(target_os = "android"))]
        {
            let c = ctl.clone();
            select::on_drop(move |path| c.dropped(path));
        }
    }
    on!(on_unlock_more, |p| unlock_more);
    on!(on_lock_hidden, lock_hidden);
    on!(on_wipe_unopened, wipe_unopened);
    {
        let k = ui.global::<Keyfiles>();
        let c = ctl.clone();
        k.on_add(move |slot| {
            let (c2, slot) = (c.clone(), slot.to_string());
            c.spawn(async move { c2.add_keyfiles(slot).await });
        });
        let c = ctl.clone();
        k.on_clear(move |slot| {
            let (c2, slot) = (c.clone(), slot.to_string());
            c.spawn(async move { c2.clear_keyfiles(slot).await });
        });
        let c = ctl.clone();
        k.on_make(move || {
            let c2 = c.clone();
            c.spawn(async move { c2.make_keyfile().await });
        });
    }
    on!(on_profile_picture, |a| profile_picture);
    on!(on_create_hidden, |p| create_hidden);
    on!(on_delete_hidden, |p| delete_hidden);
    on!(on_select_account, |id| select_account);
    on!(on_select_room, |id| select_room);
    on!(on_search_rooms, |q| search_rooms);
    on!(on_send, |t| send);
    on!(on_message_action, |a, id| message_action);
    on!(on_clear_messages, |n| clear_messages);
    {
        let c = ctl.clone();
        ui.on_cancel_downloads(move || c.cancel.notify_waiters());
        let c = ctl.clone();
        ui.on_cancel_uploads(move || c.cancel_uploads());
    }
    #[cfg(any(target_os = "linux", target_os = "android", windows))]
    {
        let c = ctl.clone();
        ui.global::<Player>().on_toggle(move |id| {
            let (loading, large) = c.ui.upgrade().map(|u| {
                let p = u.global::<Player>();
                (p.get_loading() && p.get_id() == id, p.get_large())
            }).unwrap_or_default();
            if player::is_loaded(&id) {
                player::toggle(&c.ui);
            } else if !loading {
                // Started again from the big view: big again (it came back
                // small, in its message, which may not be on screen).
                let (c2, id) = (c.clone(), id.to_string());
                let what = if large { "play-big" } else { "play" };
                c.spawn(async move { c2.message_action(what.into(), id).await });
            }
            // Still loading: a tap doesn't start it over (a tap that opened
            // it from the files did, small, so it opened and shut).
        });
        let c = ctl.clone();
        ui.global::<Player>().on_seek(move |f| player::seek(&c.ui, f));
        let c = ctl.clone();
        ui.global::<Player>().on_mute(move || player::mute(&c.ui));
        let c = ctl.clone();
        ui.global::<Player>().on_set_volume(move |v| {
            player::set_volume(&c.ui, v);
            if v > 0 {
                c.remember_volume(v);
            }
        });
        let c = ctl.clone();
        ui.global::<Player>().on_toggle_loop(move || player::toggle_loop(&c.ui));
        let c = ctl.clone();
        ui.global::<Player>().on_toggle_subtitles(move || player::subtitles(&c.ui));
        let c = ctl.clone();
        ui.global::<Player>().on_pick_subtitles(move |n| player::pick_subtitles(&c.ui, n));
        let c = ctl.clone();
        ui.global::<Player>().on_set_large(move |on| {
            // Opened from the files, with nowhere smaller to go: stopped.
            if !on && PLAY_BIG.swap(false, std::sync::atomic::Ordering::Relaxed) {
                player::stop(&c.ui)
            } else {
                player::set_large(&c.ui, on)
            }
        });
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    {
        let c = ctl.clone();
        ui.global::<Player>().on_toggle(move |id| {
            let (c2, id) = (c.clone(), id.to_string());
            c.spawn(async move { c2.message_action("play".into(), id).await });
        });
    }
    on!(on_profile_action, |a, user| profile_action);
    on!(on_profile_requested, |user| profile_requested);
    on!(on_verify_action, |a| verify_action);
    on!(on_profile_edit, |a, id, v| profile_edit);
    {
        // The Writing style tab's "Try it": how a message would go out.
        let c = ctl.clone();
        ui.on_try_writing(move |id, text| s(c.written(id.parse::<AccountId>().ok(), &text)));
    }
    on!(on_open_room_info, open_room_info);
    on!(on_room_files, |what| room_files);
    on!(on_room_invite, |users| room_invite);
    on!(on_room_edit, |n, t| room_edit);
    on!(on_set_join_rule, |r| set_join_rule);
    on!(on_room_avatar, |a| room_avatar);
    on!(on_forward_search, |q| forward_search);
    on!(on_open_bookmarks, open_bookmarks);
    {
        let c = ctl.clone();
        ui.global::<Prefs>().on_save_writing_words(move |text| {
            let (c2, text) = (c.clone(), text.to_string());
            c.spawn(async move { c2.save_own_words(text).await });
        });
    }
    on!(on_find_search, |q| find_search);
    on!(on_find_older, find_older);
    on!(on_find_go, |id| find_go);
    on!(on_bookmarks_search, |q| bookmarks_search);
    on!(on_bookmark_open, |room, event| bookmark_open);
    on!(on_bookmark_remove, |room, event| bookmark_remove);
    on!(on_forward_to, |id| forward_to);
    on!(on_forward_pick_account, |id| forward_pick_account);
    {
        let c = ctl.clone();
        ui.on_emoji_search(move |q| c.emoji_search(q.to_string()));
    }
    ui.set_emoji_rows(emoji_rows(&emoji::search("")));
    ui.set_quick_reactions(ModelRc::new(VecModel::from(quick_reactions())));
    on!(on_create_room, |n, t, public, alias, enc, inv, hidden, pq, space| create_room);
    on!(on_start_dm, |user, enc, pq| start_dm);
    on!(on_login, |hs, u, p, t, px, ag, reg, tok| login);
    {
        let c = ctl.clone();
        ui.on_signup_answer(move |kind, text| c.signup_answer(kind, text.to_string()));
    }
    {
        // A dragged account moves in the rail at once; the saved order follows.
        let c = ctl.clone();
        // The order shown is what's saved (not "N places from where it was",
        // which a second drag before the first was saved counted from the
        // wrong place). Each vault's accounts stay together.
        ui.on_account_menu(move |a, id| {
            if let Some(n) = a.strip_prefix("move:").and_then(|n| n.parse::<i64>().ok()) {
                let vaults = c.st.lock().unwrap().account_vaults.clone();
                let vault_of = |rid: &str| rid.parse::<AccountId>().ok().and_then(|x| vaults.get(&x).cloned());
                let shown = ui::with(|m| {
                    let rows = m.accounts.row_count();
                    let i = (0..rows).find(|&i| m.accounts.row_data(i).is_some_and(|r| r.id == id))?;
                    let mine = vault_of(&id);
                    let same = |k: usize| m.accounts.row_data(k).is_some_and(|r| vault_of(&r.id) == mine);
                    let (mut lo, mut hi) = (i, i);
                    while lo > 0 && same(lo - 1) {
                        lo -= 1;
                    }
                    while hi + 1 < rows && same(hi + 1) {
                        hi += 1;
                    }
                    let to = (i as i64 + n).clamp(lo as i64, hi as i64) as usize;
                    if to == i {
                        return None;
                    }
                    let row = m.accounts.remove(i);
                    m.accounts.insert(to, row);
                    Some((0..m.accounts.row_count()).filter_map(|k| m.accounts.row_data(k)?.id.parse::<AccountId>().ok()).collect::<Vec<_>>())
                })
                .flatten();
                if let Some(shown) = shown {
                    let c2 = c.clone();
                    c.spawn(async move {
                        if let Err(e) = c2.mgr.set_account_order(&shown).await {
                            c2.status(format!("{e:#}"));
                        }
                    });
                }
                return;
            }
            let c2 = c.clone();
            let (a, id) = (a.to_string(), id.to_string());
            c.spawn(async move { c2.account_menu(a, id).await });
        });
    }
    on!(on_room_menu, |a, id| room_menu);
    {
        let c = ctl.clone();
        ui.on_set_pq_off(move |off| c.set_pq_off(off));
    }
    {
        let c = ctl.clone();
        ui.on_set_seal_on(move |on| {
            let c2 = c.clone();
            c.spawn(async move { c2.set_seal_on(on).await });
        });
    }
    {
        let c = ctl.clone();
        ui.on_hide_ecc_note(move || c.hide_ecc_note());
    }
    {
        let c = ctl.clone();
        ui.on_hide_device_note(move || c.hide_device_note());
    }
    on!(on_move_to_pq, move_to_pq);
    {
        let c = ctl.clone();
        #[cfg(not(target_os = "android"))]
        ui.on_paste_files(move || c.paste_files());
        #[cfg(target_os = "android")]
        ui.on_paste_files(move || {
            let _ = &c;
            false
        });
    }
    {
        let c = ctl.clone();
        ui.on_files_pasted(move |list| {
            let paths: Vec<PathBuf> = list.lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect();
            c.files_pasted(paths);
        });
    }
    on!(on_accept_pq_identity, |user, identity| accept_pq_identity);
    on!(on_room_encrypt, room_encrypt);
    on!(on_space_child, |id, add| space_child);
    on!(on_move_room, |id, dy| move_room);
    on!(on_explore_search, |srv, q| explore_search);
    on!(on_explore_join, |t| explore_join);
    on!(on_explore_more, explore_more);
    on!(on_open_settings, |id| open_settings);
    {
        // AccountForm holds an image (not Send): take the text out on the UI thread.
        let c = ctl.clone();
        ui.on_save_account(move |f| {
            let c2 = c.clone();
            let data = (f.id.to_string(), f.label.to_string(), f.tags.to_string(), f.proxy.to_string());
            c.spawn(async move { c2.save_account(data).await });
        });
    }
    on!(on_recover, |k| recover);
    on!(on_logout, |id| logout);
    on!(on_save_agent, |f| save_agent);
    on!(on_test_agent, |f| test_agent);
    on!(on_card_action, |a, f| card_action);
    on!(on_filter_models, |q| filter_models);
    on!(on_filter_image_models, |q| filter_image_models);
    on!(on_change_passphrase, |o, n| change_passphrase);
    on!(on_attach, attach);
    on!(on_cancel_reply, cancel_reply);
    on!(on_save_sticker, |n| save_sticker);
    on!(on_create_poll, |q, a, d, m| create_poll);
    on!(on_remove_sticker, |n| remove_sticker);
    on!(on_send_sticker, |n| send_sticker);
    on!(on_open_stickers, open_stickers);
    on!(on_open_topic, open_topic);
    {
        let c = ctl.clone();
        ui.on_remove_pending_file(move |i| c.remove_pending_file(i));
    }
    on!(on_load_older, load_older);
    on!(on_window_up, window_up);
    on!(on_window_down, window_down);
    on!(on_jump_latest, jump_latest);
    on!(on_jump_last_read, jump_last_read);
    on!(on_remove_agent, remove_agent);
    on!(on_lock, lock);
    {
        let c = ctl.clone();
        ui.on_detect_api(move |url, key| {
            let c2 = c.clone();
            let sel = c.ui.upgrade().map(|u| u.get_nav_selected().to_string()).unwrap_or_default();
            let Some(id) = sel.strip_prefix("ai:").and_then(|i| i.parse::<AccountId>().ok()) else { return };
            let (url, key) = (url.to_string(), key.to_string());
            c.spawn(async move { c2.detect_api(id, url, key).await });
        });
    }
    {
        // Mentions link to matrix.to: open that person's profile instead.
        let c = ctl.clone();
        ui.on_open_link(move |l| {
            let c2 = c.clone();
            c.spawn(async move { c2.open_any_link(l.to_string()).await });
        });
    }
    {
        let c = ctl.clone();
        ui.on_filter_tag(move |t| c.cycle_tag(t.to_string()));
    }
    {
        let c = ctl.clone();
        ui.on_set_theme(move |i| c.set_theme(i));
    }
    {
        let c = ctl.clone();
        ui.on_set_auto_lock(move |i| c.set_auto_lock(i));
    }
    {
        let c = ctl.clone();
        ui.on_set_show_events(move |b| c.set_show_events(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_show_hidden(move |b| c.set_show_hidden(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_collapse_notices(move |b| c.set_collapse_notices(b));
        let c = ctl.clone();
        ui.on_set_boxes_on_tap(move |b| c.set_boxes_on_tap(b));
        let c = ctl.clone();
        ui.on_set_quiet_counts(move |b| c.set_quiet_counts(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_allow_screenshots(move |b| c.set_allow_screenshots(b));
        let c = ctl.clone();
        ui.on_set_utc_times(move |b| c.set_utc_times(b));
    }
    // Android: the apps files may go to, and the sheet that offers them.
    #[cfg(target_os = "android")]
    file_apps::install(&ui, ctl.settings.clone(), ctl.mgr.data_dir().to_owned());
    {
        let c = ctl.clone();
        ui.on_set_typst(move |b| c.set_typst(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_forward_as_is(move |b| c.set_forward_as_is(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_forward_confirm(move |b| c.set_forward_confirm(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_twin_keys(move |b| c.set_twin_keys(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_auto_update(move |b| c.set_auto_update(b));
    }
    on!(on_check_update, check_update);
    on!(on_whats_new, whats_new);
    on!(on_install_update, install_update);
    {
        let c = ctl.clone();
        ui.on_set_dev_mode(move |b| c.set_dev_mode(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_notify_level(move |i| c.set_notify_level(i));
    }
    {
        let c = ctl.clone();
        ui.on_set_key_sharing(move |i| c.set_key_sharing(i));
    }
    {
        let c = ctl.clone();
        ui.on_set_link_previews(move |i| c.set_link_previews(i));
        let c = ctl.clone();
        ui.on_set_invidious(move |t| c.set_invidious(t.to_string()));
    }
    {
        let c = ctl.clone();
        ui.on_rooms_hidden_changed(move |on| {
            let mut prefs = c.settings.lock().unwrap();
            if prefs.rooms_hidden != on {
                prefs.rooms_hidden = on;
                c.save_settings();
            }
        });
    }
    {
        let c = ctl.clone();
        ui.on_set_send_typing(move |b| c.set_send_typing(b));
        let c = ctl.clone();
        ui.on_set_send_reads(move |b| c.set_send_reads(b));
        let c = ctl.clone();
        ui.on_picker_view_picked(move |grid| {
            #[cfg(target_os = "android")]
            picker::set_choice(Some(grid));
            let mut prefs = c.settings.lock().unwrap();
            prefs.picker_grid = Some(grid);
            c.save_settings();
        });
        let c = ctl.clone();
        ui.on_go_to_pinned(move |id| {
            let c2 = c.clone();
            c.spawn(async move { c2.go_to_pinned(id.to_string()).await });
        });
        let c = ctl.clone();
        ui.on_set_voice_messages(move |b| c.set_voice_messages(b));
        let c = ctl.clone();
        ui.on_set_voice_calls(move |b| c.set_voice_calls(b));
        let c = ctl.clone();
        ui.on_set_change_voice(move |b| c.set_change_voice(b));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let c = ctl.clone();
            ui.on_call_start(move || {
                let c = c.clone();
                c.clone().spawn(async move { c.call_start().await });
            });
            let c = ctl.clone();
            ui.on_call_answer(move || {
                let c = c.clone();
                c.clone().spawn(async move { c.call_answer().await });
            });
            let c = ctl.clone();
            ui.on_call_hangup(move || {
                let c = c.clone();
                c.clone().spawn(async move { c.call_hangup().await });
            });
            let c = ctl.clone();
            ui.on_call_mute(move || c.call_mute());
            let c = ctl.clone();
            ui.on_check_relay(move || {
                let c = c.clone();
                c.clone().spawn(async move { c.call_check_relay().await });
            });
        }
        let c = ctl.clone();
        ui.on_set_large_videos(move |b| c.set_large_videos(b));
        let c = ctl.clone();
        ui.on_voice_start(move || c.voice_start());
        let c = ctl.clone();
        ui.on_voice_cancel(move || c.voice_cancel());
        let c = ctl.clone();
        ui.on_voice_send(move || c.voice_send());
        let c = ctl.clone();
        ui.on_set_spell_check(move |b| c.set_spell_check(b));
        let c = ctl.clone();
        ui.on_set_writing(move |k, b| c.set_writing(&k, b));
        {
            let weak = ui.as_weak();
            ui.on_spell_refresh(move || {
                if let Some(u) = weak.upgrade() {
                    spell_marks::soon(&u);
                }
            });
            let weak = ui.as_weak();
            ui.on_spell_replace(move |w| {
                if let Some(u) = weak.upgrade() {
                    spell_marks::replace(&u, &w);
                }
            });
            let (c, weak) = (ctl.clone(), ui.as_weak());
            ui.on_spell_add(move || {
                let (Some(u), Some(word)) = (weak.upgrade(), spell_marks::take_clicked_word())
                else {
                    return;
                };
                spell::add_custom([word.clone()]);
                spell_marks::recheck(&u);
                let c2 = c.clone();
                c.spawn(async move { c2.save_spell_word(word).await });
            });
        }
        let c = ctl.clone();
        ui.on_set_link_posters(move |b| c.set_link_posters(b));
    }
    {
        let c = ctl.clone();
        ui.on_set_security_notes(move |b| c.set_security_notes(b));
        let c = ctl.clone();
        ui.on_set_ask_file_servers(move |b| c.set_ask_file_servers(b));
        let c = ctl.clone();
        ui.on_set_ask_room_servers(move |b| c.set_ask_room_servers(b));
        let c = ctl.clone();
        ui.on_set_upload(move |k, v| c.set_upload(k.as_str(), v));
        let c = ctl.clone();
        ui.on_set_clear_command(move |t| c.set_clear_command(t.to_string()));
        let c = ctl.clone();
        ui.on_set_menu_entry(move |k, b| c.set_menu_entry(k.to_string(), b));
        let f = ui.global::<Filters>();
        let c = ctl.clone();
        f.on_set_rule(move |w, p, v, x| {
            let c2 = c.clone();
            c.spawn(async move { c2.set_media_rule(w.to_string(), p, v, x).await });
        });
        let c = ctl.clone();
        f.on_remove_rule(move |w| {
            let c2 = c.clone();
            c.spawn(async move { c2.remove_media_rule(w.to_string()).await });
        });
        let c = ctl.clone();
        f.on_load_blocked(move || {
            let c2 = c.clone();
            c.spawn(async move { c2.load_blocked().await });
        });
        let c = ctl.clone();
        f.on_unblock(move |a, w| {
            let c2 = c.clone();
            let (a, w) = (a.to_string(), w.to_string());
            c.spawn(async move { c2.unblock(a, w).await });
        });
    }
    {
        let c = ctl.clone();
        ui.on_draft_edited(move |t| {
            let text = t.to_string();
            let c2 = c.clone();
            c.spawn(async move { c2.draft_edited(text).await });
        });
    }
    on!(on_thread_send, |t| thread_send);
    {
        let c = ctl.clone();
        ui.on_pick_suggestion(move |insert, user| c.pick_suggestion(insert.to_string(), user.to_string()));
    }
    {
        let c = ctl.clone();
        ui.on_activity(move || c.touch());
    }

    rt.spawn(ctl.clone().pump());
    rt.spawn(ctl.clone().auto_lock_loop());
    #[cfg(all(unix, not(target_os = "android")))]
    rt.spawn(quit_on_signal());
    // Lock (saving the stores into the vaults) however the window loop ends,
    // even when it ends with an error (the display went away at logout).
    let ran = ui.run();
    rt.block_on(ctl.mgr.lock_all());
    whisker_core::stores::shred_dir(&media_dir(ctl.mgr.data_dir()));
    share::stop_listening(ctl.mgr.data_dir());
    Ok(ran?)
}

/// Ends the window loop when the system asks Whisker to stop (shutdown,
/// logout, `kill`, Ctrl+C in a terminal), so it locks and saves like a
/// normal close. Without this the newest encryption keys, which live in a
/// RAM folder until saved into the vault, would be lost.
#[cfg(all(unix, not(target_os = "android")))]
async fn quit_on_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut hup), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
        signal(SignalKind::interrupt()),
    ) else {
        tracing::warn!("can't watch for shutdown signals");
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = hup.recv() => {}
        _ = int.recv() => {}
    }
    tracing::info!("asked to stop: locking and saving");
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
}

/// `<app data>/no_backup`, the folder Android's `getNoBackupFilesDir`
/// names, next to `files`. Data an older version kept in `files` moves
/// there first (the same disk, so it's a rename).
#[cfg(target_os = "android")]
fn no_backup_dir(files: &std::path::Path) -> PathBuf {
    let Some(base) = files.parent() else { return files.to_owned() };
    let dir = base.join("no_backup");
    if std::fs::create_dir_all(&dir).is_err() {
        return files.to_owned();
    }
    for e in std::fs::read_dir(files).into_iter().flatten().flatten() {
        let to = dir.join(e.file_name());
        if !to.exists() {
            let _ = std::fs::rename(e.path(), to);
        }
    }
    dir
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    use std::sync::atomic::{AtomicI32, Ordering};
    // The task Whisker's window is in (0 until it's running).
    static TASK: AtomicI32 = AtomicI32::new(0);
    let shares = share::android::intent_shares(&app);
    // Sharing to Whisker while it's open starts a second copy of the
    // activity (in the sharing app's task). Hand the share to the running
    // one, bring it to the front, and close this one.
    let task = TASK.load(Ordering::SeqCst);
    if task != 0 {
        share::deliver(shares);
        share::android::bring_to_front(&app, task);
        return;
    }
    TASK.store(share::android::task_id(&app).unwrap_or(-1), Ordering::SeqCst);
    // This activity is the one the rest of Whisker talks to (not the
    // passing one a share starts, above).
    droid::set_app(&app);
    droid::clear_picked();
    if !shares.is_empty() {
        share::deliver(shares);
    }
    // No screenshots, screen recording or picture in the recent-apps list:
    // chats stay on the screen only (until the settings, read once it runs,
    // say screenshots are allowed).
    // (Not in a test build for the emulator: see droid::allow_screenshots.)
    if option_env!("WHISKER_ALLOW_SCREENSHOTS").is_none() {
        use slint::android::android_activity::WindowManagerFlags;
        app.set_window_flags(WindowManagerFlags::SECURE, WindowManagerFlags::empty());
    }
    // App-private storage only (never a shared temporary folder), and its
    // no_backup folder: Android leaves that out of cloud and device backups,
    // which would otherwise give someone copies of the vault folder over
    // time (and show which file changes).
    let Some(files) = app.internal_data_path() else {
        eprintln!("whisker: no app-private storage; not starting");
        return;
    };
    let dir = no_backup_dir(&files);
    // Certificate authorities the user added to the phone are trusted too.
    whisker_core::tls::add_roots(droid::user_certificates());
    // No ffmpeg on phones: their own tools make video posters and strip metadata.
    player::media::install();
    slint::android::init(app).expect("Slint Android backend");
    if let Err(e) = run(dir) {
        eprintln!("whisker: {e:#}");
    }
    TASK.store(0, Ordering::SeqCst);
}






/// The models on the open AI page's service that can see pictures (None
/// until it's listed), for `ModelInfo.sees`.
static VISION: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Shows the message menu entries that aren't in `hidden`.
/// Message menu entries that are off until turned on in Settings.
const MENU_OFF_BY_DEFAULT: &[&str] = &["quote", "open-media", "copy-link", "profile", "copy-id", "source", "block"];

/// Whether a message menu entry shows. `hidden` holds the entries turned
/// off, and "+entry" for ones that are off by default but turned on.
fn menu_entry_on(hidden: &std::collections::BTreeSet<String>, key: &str) -> bool {
    if MENU_OFF_BY_DEFAULT.contains(&key) { hidden.contains(&format!("+{key}")) } else { !hidden.contains(key) }
}

fn apply_rules(ui: &AppWindow, rules: &[filters::MediaRule]) {
    let rows: Vec<MediaRuleRow> = rules.iter().map(|r| MediaRuleRow { who: s(&r.who), pictures: r.pictures, videos: r.videos, files: r.files }).collect();
    ui.global::<Filters>().set_rules(ModelRc::new(VecModel::from(rows)));
}

fn apply_menu(ui: &AppWindow, hidden: &std::collections::BTreeSet<String>) {
    let p = ui.global::<Prefs>();
    let on = |k: &str| menu_entry_on(hidden, k);
    p.set_menu_react(on("react"));
    p.set_menu_reply(on("reply"));
    p.set_menu_thread(on("thread"));
    p.set_menu_forward(on("forward"));
    p.set_menu_quote(on("quote"));
    p.set_menu_copy(on("copy"));
    p.set_menu_open_media(on("open-media"));
    p.set_menu_open_links(on("open-links"));
    p.set_menu_copy_link(on("copy-link"));
    p.set_menu_copy_file(on("copy-file"));
    p.set_menu_profile(on("profile"));
    p.set_menu_copy_id(on("copy-id"));
    p.set_menu_source(on("source"));
    p.set_menu_block(on("block"));
}

/// Whether we may delete (other people's messages, our own) in `room`.
async fn clear_rights(room: &matrix_sdk::Room) -> (bool, bool) {
    match (room.power_levels().await, room.client().user_id()) {
        (Ok(pl), Some(me)) => (pl.user_can_redact_event_of_other(me), pl.user_can_redact_own_event(me)),
        _ => (false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AVIF files go to Whisker's own decoder even though the image crate
    /// knows the format by name (it says "not supported" when asked to
    /// decode one): `AVIF_SAMPLES` names a folder of them.
    #[test]
    #[ignore]
    fn avif_pictures_show() {
        let dir = std::path::PathBuf::from(std::env::var("AVIF_SAMPLES").unwrap());
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "avif") {
                let px = decode_within(&std::fs::read(&path).unwrap(), 400, 400, false, false);
                assert!(px.is_ok(), "{}: {:?}", path.display(), px.err());
            }
        }
    }

    /// The window of drawn rows: the newest `shown` by default, ending at
    /// `end` once scrolled back, and back to following the newest when
    /// `end` is the last.
    #[test]
    fn the_window_cuts_rows() {
        let ids: Vec<OwnedEventId> = (0..500).map(|i| format!("$e{i}").try_into().unwrap()).collect();
        let mut w = Win::default();
        let mut rows = ids.clone();
        w.cut(&mut rows, |r| r);
        assert_eq!((rows.len(), w.above, w.below), (WINDOW, 300, 0));
        assert_eq!(rows.last(), ids.last());
        let mut w = Win { end: Some(ids[249].clone()), shown: WINDOW + 60, ..Default::default() };
        let mut rows = ids.clone();
        w.cut(&mut rows, |r| r);
        // Only 250 are there to draw up to it.
        assert_eq!((rows.len(), w.above, w.below), (250, 0, 250));
        assert_eq!(rows.first(), ids.first());
        assert_eq!(w.drawn.last(), ids.get(249));
        let mut w = Win { end: Some(ids[499].clone()), ..Default::default() };
        w.cut(&mut ids.clone(), |r| r);
        assert!(w.end.is_none(), "at the newest: following new ones again");
    }

    /// In the real window: a video's speaker opens its sound level standing
    /// right above it, on the video, wherever the chat is scrolled.
    #[test]
    fn the_sound_level_opens_on_the_video() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        let picture = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(320, 180));
        let text = |i: usize| MessageItem { id: format!("$t{i}").into(), name: "Someone".into(), body: format!("message {i}").into(), blocks: ui::blocks(&format!("message {i}")), first: true, ..Default::default() };
        let mut rows: Vec<MessageItem> = (0..30).map(text).collect();
        rows.push(MessageItem { id: "$video".into(), name: "Someone".into(), media: 2, picture, picture_width: 320.0, picture_height: 180.0, first: true, ..Default::default() });
        rows.extend((30..33).map(text));
        ui::with(|m| ui::sync_rows(&m.messages, rows, |a, b| a.id == b.id));
        w.global::<Player>().set_id("$video".into());
        let settle = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        let bars: Vec<_> = ElementHandle::find_by_element_type_name(&w, "VideoBar").collect();
        assert_eq!(bars.len(), 1, "build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the video's controls show");
        let (at, size) = (bars[0].absolute_position(), bars[0].size());
        // The speaker: third from the right (size 16px, repeat... see VideoBar).
        let speaker = slint::LogicalPosition::new(at.x + size.width - 8.0 - 16.0 - 8.0 - 9.0, at.y + size.height - 15.0);
        w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: speaker, button: slint::platform::PointerEventButton::Left });
        w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: speaker, button: slint::platform::PointerEventButton::Left });
        settle();
        let mute = ElementHandle::find_by_element_type_name(&w, "Text").find(|t| matches!(t.accessible_label().as_deref(), Some("Mute" | "Unmute"))).expect("the sound level opened");
        let (m, video_top) = (mute.absolute_position(), at.y + size.height - 180.0);
        assert!(m.y < at.y && m.y > video_top, "the sound level stands above the controls, on the video ({} vs {video_top}..{})", m.y, at.y);
        assert!((m.x + mute.size().width / 2.0 - speaker.x).abs() < 20.0, "right above the speaker ({} vs {})", m.x, speaker.x);
        // The chat moving doesn't close it.
        w.global::<Player>().set_bar_hold(true);
        settle();
        assert!(ElementHandle::find_by_element_type_name(&w, "Text").any(|t| matches!(t.accessible_label().as_deref(), Some("Mute" | "Unmute"))));
        // The speaker again closes it.
        w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: speaker, button: slint::platform::PointerEventButton::Left });
        w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: speaker, button: slint::platform::PointerEventButton::Left });
        settle();
        assert!(!ElementHandle::find_by_element_type_name(&w, "Text").any(|t| matches!(t.accessible_label().as_deref(), Some("Mute" | "Unmute"))), "closed again");
    }

    /// In the real window: a bot's notice folded to its first line opens
    /// with a click.
    #[test]
    fn folded_notices_open_with_a_click() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        w.global::<Prefs>().set_collapse_notices(true);
        let body = "Build 41 passed\nall 212 tests, in 3 minutes";
        let item = MessageItem { id: "$bot".into(), name: "CI".into(), body: body.into(), blocks: ui::blocks(body), first: true, bot: true, bot_line: "Build 41 passed".into(), ..Default::default() };
        ui::with(|m| ui::sync_rows(&m.messages, vec![item], |a, b| a.id == b.id));
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        let folded = || ElementHandle::find_by_element_type_name(&w, "Text").find(|t| t.accessible_label().as_deref() == Some("Build 41 passed"));
        let whole = || ElementHandle::find_by_element_type_name(&w, "TextInput").any(|t| t.accessible_value().is_some_and(|v| v.contains("all 212 tests")));
        let line = folded().expect("build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the folded line is shown");
        assert!(!whole(), "folded: only its first line");
        let at = line.absolute_position();
        let size = line.size();
        let pos = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: pos, button: slint::platform::PointerEventButton::Left });
        w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: pos, button: slint::platform::PointerEventButton::Left });
        settle();
        assert!(folded().is_none() && whole(), "opened: all of it");
    }

    /// Ctrl+F opens Find in chat; its results are listed, and a click on
    /// one asks to go to it.
    #[test]
    fn ctrl_f_finds_in_the_chat() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(380.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        let settle = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        // Typing in the message box, as usual.
        w.set_focus_request(w.get_focus_request() + 1);
        settle();
        assert!(!w.get_find_open());
        use slint::platform::{Key, WindowEvent};
        // A click in the message box, as when typing.
        let c = ElementHandle::find_by_element_type_name(&w, "TextInput").find(|t| t.accessible_description().as_deref() == Some("composer")).expect("build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the composer is drawn");
        let (at, size) = (c.absolute_position(), c.size());
        let pos = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        w.window().dispatch_event(WindowEvent::PointerPressed { position: pos, button: slint::platform::PointerEventButton::Left });
        w.window().dispatch_event(WindowEvent::PointerReleased { position: pos, button: slint::platform::PointerEventButton::Left });
        settle();
        w.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
        w.window().dispatch_event(WindowEvent::KeyPressed { text: "f".into() });
        w.window().dispatch_event(WindowEvent::KeyReleased { text: "f".into() });
        w.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
        settle();
        assert!(w.get_find_open(), "Ctrl+F opens the bar");
        let went = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let g = went.clone();
        w.on_find_go(move |id| *g.borrow_mut() = id.to_string());
        w.set_find_results(ModelRc::new(VecModel::from(vec![FindItem { id: "$hit".into(), who: "Ann".into(), when: "Today, 10:00".into(), text: "the old mill".into(), initial: "A".into(), hue: 1 }])));
        w.set_find_status("1 found".into());
        settle();
        let row = ElementHandle::find_by_element_type_name(&w, "Text").find(|t| t.accessible_label().as_deref() == Some("the old mill")).expect("build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the result is listed");
        let (at, size) = (row.absolute_position(), row.size());
        let pos = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        w.window().dispatch_event(WindowEvent::PointerPressed { position: pos, button: slint::platform::PointerEventButton::Left });
        w.window().dispatch_event(WindowEvent::PointerReleased { position: pos, button: slint::platform::PointerEventButton::Left });
        settle();
        assert_eq!(went.borrow().as_str(), "$hit");
        // Another room: the bar closes.
        w.set_current_room("!other:x.org".into());
        settle();
        assert!(!w.get_find_open());
    }

    /// A bookmarked message has its ribbon; the Bookmarks list shows a
    /// bookmark, a click on it asks to open it, and its ✕ to take it away.
    #[test]
    fn bookmarks_show_and_open() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        let item = MessageItem { id: "$m".into(), name: "Ann".into(), body: "the recipe".into(), blocks: ui::blocks("the recipe"), first: true, bookmarked: true, ..Default::default() };
        ui::with(|m| ui::sync_rows(&m.messages, vec![item], |a, b| a.id == b.id));
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        let ribbons = || ElementHandle::find_by_accessible_label(&w, "Bookmarked").count();
        assert_eq!(ribbons(), 1, "build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the message has its ribbon");
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let o = opened.clone();
        w.on_bookmark_open(move |r, e| o.borrow_mut().push(format!("open {r} {e}")));
        let o = opened.clone();
        w.on_bookmark_remove(move |r, e| o.borrow_mut().push(format!("remove {r} {e}")));
        w.set_bookmarks(ModelRc::new(VecModel::from(vec![BookmarkItem { room: "!r:x.org".into(), event: "$m".into(), who: "Ann".into(), place: "Kitchen".into(), when: "Mon".into(), text: "the recipe".into(), initial: "A".into(), hue: 3, gone: false }])));
        w.set_bookmarks_total(1);
        w.set_bookmarks_open(true);
        settle();
        assert!(w.get_messages_covered(), "the list covers the messages");
        let place = ElementHandle::find_by_element_type_name(&w, "Text").find(|t| t.accessible_label().as_deref() == Some("in Kitchen")).expect("the bookmark is listed");
        let click = |at: slint::LogicalPosition| {
            w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: at, button: slint::platform::PointerEventButton::Left });
            w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: at, button: slint::platform::PointerEventButton::Left });
            settle();
        };
        let (at, size) = (place.absolute_position(), place.size());
        click(slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0));
        assert_eq!(opened.borrow().as_slice(), ["open !r:x.org $m"]);
        // The row's ✕: the last one drawn (the card's own is first).
        let x = ElementHandle::find_by_element_type_name(&w, "IconBtn").filter(|b| b.size().width < 28.0).last().expect("its ✕");
        let (at, size) = (x.absolute_position(), x.size());
        click(slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0));
        assert_eq!(opened.borrow().last().map(String::as_str), Some("remove !r:x.org $m"));
    }

    /// Settings → General has tabs; Filters lists the attachment rules and
    /// asks for the blocked list when it opens.
    #[test]
    fn settings_tabs_show_the_filters() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 700.0));
        w.show().unwrap();
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let a = asked.clone();
        w.global::<Filters>().on_load_blocked(move || a.set(a.get() + 1));
        apply_rules(&w, &[filters::MediaRule { who: "spam.org".into(), pictures: true, videos: false, files: true }]);
        w.set_screen(2);
        w.set_nav_selected("general".into());
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        let text = |t: &str| ElementHandle::find_by_element_type_name(&w, "Text").find(|e| e.accessible_label().as_deref() == Some(t));
        assert!(text("Appearance").is_some(), "build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; General opens on its first tab");
        assert!(text("Hide attachments").is_none());
        let tab = text("Filters").expect("the Filters tab");
        let (at, size) = (tab.absolute_position(), tab.size());
        let pos = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: pos, button: slint::platform::PointerEventButton::Left });
        w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: pos, button: slint::platform::PointerEventButton::Left });
        settle();
        assert!(text("Hide attachments").is_some() && text("Appearance").is_none(), "the Filters tab shows");
        assert!(text("spam.org").is_some() && text("✓ Pictures").is_some() && text("Videos").is_some(), "the rule and its kinds");
        assert_eq!(asked.get(), 1, "the blocked list is asked for");
    }

    /// In the real window: rows coming in above what's read, or going at
    /// the bottom with `anchor-top`, don't move what's on screen, and
    /// scrolling near either end of the drawn rows asks for more.
    #[test]
    fn moving_the_window_keeps_the_view() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        let item = |i: usize| MessageItem { id: format!("$e{i}").into(), name: "Someone".into(), body: format!("message {i} with a few words in it").into(), notice: true, ..Default::default() };
        let show = |r: std::ops::Range<usize>| ui::with(|m| ui::sync_rows(&m.messages, r.map(item).collect(), |a, b| a.id == b.id));
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        // Which message is at the top of the view, and where.
        let first_seen = || {
            ElementHandle::find_by_element_type_name(&w, "Text")
                .filter_map(|t| {
                    let n: usize = t.accessible_label()?.strip_prefix("message ")?.split(' ').next()?.parse().ok()?;
                    let y = t.absolute_position().y;
                    (y >= 0.0).then_some((y, n))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(y, n)| (n, y.round()))
                .unwrap()
        };
        let (ups, downs) = (std::rc::Rc::new(std::cell::Cell::new(0)), std::rc::Rc::new(std::cell::Cell::new(0)));
        { let u = ups.clone(); w.on_window_up(move || u.set(u.get() + 1)); }
        { let d = downs.clone(); w.on_window_down(move || d.set(d.get() + 1)); }
        w.set_has_above(true);
        show(1800..2000);
        settle();
        assert!(ElementHandle::find_by_element_type_name(&w, "Text").count() > 0, "build with SLINT_EMIT_DEBUG_INFO=1 to run window tests");
        let scroll = |dy: f32| {
            w.window().dispatch_event(slint::platform::WindowEvent::PointerScrolled { position: slint::LogicalPosition::new(600.0, 300.0), delta_x: 0.0, delta_y: dy });
            settle();
        };
        // Up towards the top of the drawn rows: asks for the ones above.
        for _ in 0..200 {
            if ups.get() > 0 { break; }
            scroll(120.0);
        }
        assert!(ups.get() > 0, "never asked for the rows above");
        let before = first_seen();
        // They come in above: the same message stays where it was.
        show(1740..2000);
        settle();
        assert_eq!(first_seen(), before, "rows coming in above moved the view");
        // The newest go, counted from the top: still the same.
        w.set_anchor_top(true);
        w.set_has_newer(true);
        show(1740..1940);
        settle();
        assert_eq!(first_seen(), before, "rows going at the bottom moved the view");
        assert!(!w.get_stick_bottom(), "not at the end while newer rows aren't drawn");
        // Down towards the bottom of the drawn rows: asks for the newer ones.
        w.set_has_above(false);
        for _ in 0..400 {
            if downs.get() > 0 { break; }
            scroll(-120.0);
        }
        assert!(downs.get() > 0, "never asked for the newer rows");
        let before = first_seen();
        w.set_anchor_top(true);
        show(1740..2000);
        settle();
        assert_eq!(first_seen(), before, "rows coming in below moved the view");
        show(1800..2000);
        settle();
        assert_eq!(first_seen(), before, "rows going at the top moved the view");
    }

    /// Where you'd read up to: a "New" line under that message, and a
    /// "Jump to last read" button while it's out of view, gone once it's
    /// been seen (or straight away when it's in view from the start).
    #[test]
    fn last_read_marks_and_jumps() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        let item = |i: usize| MessageItem { id: format!("$e{i}").into(), name: "Someone".into(), body: format!("message {i} with a few words in it").into(), notice: true, ..Default::default() };
        ui::with(|m| m.messages.set_vec((0..200).map(item).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        let button = || ElementHandle::find_by_accessible_label(&w, "↑ Jump to last read").count() > 0;
        let line = || ElementHandle::find_by_accessible_label(&w, "New messages below").count() > 0;
        settle();
        // Far above the view: the button shows.
        w.set_last_read_id("$e20".into());
        w.set_last_read_seen(false);
        settle();
        assert!(button(), "no jump button");
        assert!(!w.get_last_read_seen());
        // Scrolled to it: seen, and the button goes; the line is there.
        w.set_jump_id("$e20".into());
        settle();
        assert!(w.get_last_read_seen(), "never marked seen");
        assert!(!button());
        assert!(line(), "no New line under it");
        // In view from the start: no button at all.
        w.set_jump_id("".into());
        w.set_last_read_id("".into());
        w.set_last_read_seen(false);
        settle();
        w.set_last_read_id("$e21".into());
        settle();
        assert!(w.get_last_read_seen(), "in view from the start, but not marked seen");
    }

    /// On a phone, Go to from Room info: the chat isn't drawn while the
    /// panel is open, and comes back scrolled to the message, which stays
    /// in view while what's above it grows.
    #[test]
    fn the_message_box_keeps_its_size_when_deleting() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::{Key, WindowEvent};
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(380.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        let settle = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        let composer = || {
            ElementHandle::find_by_element_type_name(&w, "TextInput")
                .find(|t| t.accessible_description().as_deref() == Some("composer"))
                .expect("build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the composer is drawn")
        };
        w.set_focus_request(w.get_focus_request() + 1);
        settle();
        for (i, line) in ["one two three four five six seven", "", "eight nine ten eleven twelve", "thirteen fourteen fifteen", "", "sixteen seventeen eighteen nineteen twenty"].iter().enumerate() {
            if i > 0 {
                w.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Shift.into() });
                w.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Return.into() });
                w.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Return.into() });
                w.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Shift.into() });
            }
            for ch in line.chars() {
                w.window().dispatch_event(WindowEvent::KeyPressed { text: ch.to_string().into() });
                w.window().dispatch_event(WindowEvent::KeyReleased { text: ch.to_string().into() });
            }
            settle();
        }
        settle();
        let flick = |c: &ElementHandle| c.size().height;
        let h1 = flick(&composer());
        w.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Backspace.into() });
        w.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Backspace.into() });
        settle();
        let h2 = flick(&composer());
        assert!(h2 + 1.0 >= h1, "the box shrank on a backspace ({h1} → {h2})");

        // A long pasted message with half of it deleted: the box does shrink, to fit what's left.
        let long = "word ".repeat(80);
        w.set_draft(long.trim_end().into());
        settle();
        let full = flick(&composer());
        w.set_draft(long[..long.len() / 2].trim_end().into());
        settle();
        let half = flick(&composer());
        assert!(half + 10.0 < full, "the box didn't shrink when half the text went ({full} → {half})");
        w.set_draft("".into());
        settle();
        let empty = flick(&composer());
        assert!(empty + 10.0 < half, "the box didn't shrink when the text went ({half} → {empty})");
    }

    #[test]
    fn dragging_on_the_picture_viewer_selects_nothing_behind_it() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(800.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        let text = |i: usize| format!("message {i} with enough words in it to be dragged across");
        let item = |i: usize| MessageItem {
            id: format!("$e{i}").into(),
            name: "Someone".into(),
            body: text(i).into(),
            blocks: ModelRc::new(VecModel::from(vec![Block { kind: 0, plain: text(i).into(), ..Default::default() }])),
            first: true,
            ..Default::default()
        };
        ui::with(|m| m.messages.set_vec((0..10).map(item).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        for _ in 0..6 {
            slint::platform::update_timers_and_animations();
            let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
        }
        // A message's text on screen, as the selection finds it.
        let spot = ElementHandle::find_by_element_type_name(&w, "TextInput")
            .find(|t| t.accessible_description().is_some_and(|d| d.starts_with("sel|m|$e9|1")))
            .map(|t| (t.absolute_position(), t.size()))
            .expect("the last message is drawn");
        let (from, to) = ((spot.0.x + 4.0, spot.0.y + spot.1.height / 2.0), (spot.0.x + spot.1.width - 4.0, spot.0.y + spot.1.height / 2.0));
        assert!(select::drag_for_tests(&w, from, to).is_some(), "dragging over the text selects it");
        // The picture viewer over it: the drag is the viewer's.
        w.set_viewer_open(true);
        assert!(select::drag_for_tests(&w, from, to).is_none(), "the drag selected text behind the viewer");
    }

    #[test]
    fn the_new_line_sits_between_messages() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(380.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        let text = |i: usize| if i == 15 { format!("message {i}\nwith a second line, and then a good deal more words after it, enough to wrap onto several lines on a phone's narrow screen") } else { format!("message {i}\nwith a second line") };
        let item = |i: usize| MessageItem {
            id: format!("$e{i}").into(),
            name: "Someone".into(),
            body: text(i).into(),
            blocks: ModelRc::new(VecModel::from(vec![Block { kind: 0, plain: text(i).into(), ..Default::default() }])),
            first: i % 3 == 0,
            ..Default::default()
        };
        let settle = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        w.global::<Prefs>().set_touch(true);
        // As a room opens: the line is known first, the messages come after,
        // and grow as they're filled in.
        w.set_last_read_id("$e15".into());
        ui::with(|m| m.messages.set_vec((0..20).map(item).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        settle();
        ui::with(|m| m.messages.set_vec((0..20).map(item).collect::<Vec<_>>()));
        ui::with(|m| {
            for i in 0..20 {
                let mut r = m.messages.row_data(i).unwrap();
                r.more_readers = 2;
                m.messages.set_row_data(i, r);
            }
        });
        settle();
        let all = || ElementHandle::find_by_element_type_name(&w, "TextInput").chain(ElementHandle::find_by_element_type_name(&w, "Text")).chain(ElementHandle::find_by_element_type_name(&w, "StyledText")).collect::<Vec<_>>();
        let find = |label: &str| {
            all().into_iter().find(|t| t.accessible_label().as_deref() == Some(label) || t.accessible_value().as_deref() == Some(label)).map(|t| (t.absolute_position().y, t.size().height))
        };
        let new = all().into_iter().find(|t| t.accessible_label().as_deref() == Some("New")).map(|t| (t.absolute_position().y, t.size().height)).expect("the New line is drawn");
        let above = find(&text(15)).expect("message 15 is drawn");
        let below = find("message 16\nwith a second line").expect("message 16 is drawn");
        assert!(new.0 >= above.0 + above.1 - 1.0, "the New line covers the message above it: {above:?} {new:?}");
        assert!(new.0 + new.1 <= below.0 + 1.0, "the New line covers the message below it: {new:?} {below:?}");
    }

    #[test]
    fn a_tapped_messages_box_goes_again_unless_ticked() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(380.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        w.global::<Prefs>().set_touch(true);
        w.global::<Prefs>().set_boxes_on_tap(true);
        let item = |i: usize, checked: bool| MessageItem {
            id: format!("$e{i}").into(),
            name: "Me".into(),
            body: format!("message {i}").into(),
            blocks: ModelRc::new(VecModel::from(vec![Block { kind: 0, plain: format!("message {i}").into(), ..Default::default() }])),
            first: i == 0,
            mine: true,
            checked,
            ..Default::default()
        };
        let settle = |ms: u64| {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        ui::with(|m| m.messages.set_vec((0..5).map(|i| item(i, i == 1)).collect::<Vec<_>>()));
        settle(10);
        // Tapped: its box shows, then goes by itself.
        w.global::<Prefs>().set_box_for("$e3".into());
        settle(1000);
        assert_eq!(w.global::<Prefs>().get_box_for(), "$e3");
        settle(4500);
        assert_eq!(w.global::<Prefs>().get_box_for(), "", "the box stayed");
        // A ticked one's stays.
        w.global::<Prefs>().set_box_for("$e1".into());
        settle(6000);
        assert_eq!(w.global::<Prefs>().get_box_for(), "$e1");
    }

    #[test]
    fn a_message_that_grows_in_place_pushes_the_next_one_down() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(380.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        w.global::<Prefs>().set_touch(true);
        let long = "Anyways i learned my lesson with some people. Don't let your guard down with them. It's war and they want to overpower you.";
        let item = |i: usize, t: &str| MessageItem {
            id: format!("$e{i}").into(),
            name: "Someone".into(),
            body: t.into(),
            blocks: ModelRc::new(VecModel::from(vec![Block { kind: 0, plain: t.into(), ..Default::default() }])),
            first: i == 0,
            ..Default::default()
        };
        let short = |i: usize| format!("message {i}");
        let settle = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        ui::with(|m| m.messages.set_vec((0..20).map(|i| item(i, &short(i))).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        settle();
        let find = |label: &str| {
            ElementHandle::find_by_element_type_name(&w, "TextInput")
                .find(|t| t.accessible_value().as_deref() == Some(label))
                .map(|t| (t.absolute_position().y, t.size().height))
        };
        for (n, how) in [(17usize, "row"), (18, "blocks")] {
            ui::with(|m| {
                let mut r = m.messages.row_data(n).unwrap();
                if how == "row" {
                    r = item(n, long);
                } else {
                    r.body = long.into();
                    r.blocks = ModelRc::new(VecModel::from(vec![Block { kind: 0, plain: long.into(), ..Default::default() }]));
                }
                m.messages.set_row_data(n, r);
            });
            settle();
            let grown = find(long).expect("the grown message is drawn");
            let next = find(&short(n + 1)).expect("the next message is drawn");
            assert!(grown.1 > 30.0, "{how}: the grown message is still one line tall: {grown:?}");
            assert!(grown.0 + grown.1 <= next.0 + 1.0, "{how}: the grown message runs under the next: {grown:?} {next:?}");
            ui::with(|m| m.messages.set_row_data(n, item(n, &short(n))));
            settle();
        }
    }

    /// The same as above, drawn by Slint's software renderer, which (like the
    /// phone's) keeps a cache of laid-out text that the testing one doesn't.
    /// Its own process: `cargo test -p whisker -- --ignored software_drawn`.
    #[test]
    #[ignore]
    fn software_drawn_message_grows_in_place() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType};
        struct P(std::rc::Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for P {
            fn create_window_adapter(&self) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(P(win.clone()))).unwrap();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::PhysicalSize::new(380, 700));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        w.global::<Prefs>().set_touch(true);
        let mut buf = vec![PremultipliedRgbaColor::default(); 1400 * 2000];
        let mut draw = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                win.request_redraw();
                let wide = win.size().width as usize;
                win.draw_if_needed(|r| {
                    let high = win.size().height as usize;
                    r.render(&mut buf[..wide * high], wide);
                });
            }
        };
        let long = "Anyways i learned my lesson with some people. Don't let your guard down with them. It's war and they want to overpower you.";
        let item = |i: usize, t: &str| MessageItem {
            id: format!("$e{i}").into(),
            name: "Someone".into(),
            body: t.into(),
            blocks: ModelRc::new(VecModel::from(vec![Block { kind: 0, plain: t.into(), ..Default::default() }])),
            first: i == 0,
            ..Default::default()
        };
        let short = |i: usize| format!("message {i}");
        let find = |label: &str| {
            ElementHandle::find_by_element_type_name(&w, "TextInput")
                .find(|t| t.accessible_value().as_deref() == Some(label))
                .map(|t| (t.absolute_position().y, t.size().height))
        };
        // Laid out wide first (the window before it's its real size), then narrow.
        ui::with(|m| m.messages.set_vec((0..20).map(|i| if i == 16 { item(i, long) } else { item(i, &short(i)) }).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        for width in [740u32, 1400, 380] {
            w.window().set_size(slint::PhysicalSize::new(width, 700));
            draw();
            let grown = find(long).expect("the long message is drawn");
            let next = find(&short(17)).expect("the next message is drawn");
            eprintln!("width {width}: {grown:?} {next:?}");
            assert!(grown.0 + grown.1 <= next.0 + 1.0, "at {width}: the long message runs under the next: {grown:?} {next:?}");
        }
        ui::with(|m| m.messages.set_row_data(16, item(16, &short(16))));
        draw();
        // A phone sets its scale factor once the app is up, which empties the text cache.
        w.window().dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.75 });
        w.window().set_size(slint::PhysicalSize::new(1045, 1925));
        draw();
        for n in [17usize, 18] {
            ui::with(|m| m.messages.set_row_data(n, item(n, long)));
            draw();
            let grown = find(long).expect("the grown message is drawn");
            let next = find(&short(n + 1)).expect("the next message is drawn");
            eprintln!("{n}: {grown:?} {next:?}");
            assert!(grown.1 > 30.0, "the grown message is still one line tall: {grown:?}");
            assert!(grown.0 + grown.1 <= next.0 + 1.0, "the grown message runs under the next: {grown:?} {next:?}");
            ui::with(|m| m.messages.set_row_data(n, item(n, &short(n))));
            draw();
        }
        // The New line comes and goes under a long message (with a day
        // divider on the next one), after the room is drawn.
        for day in ["", "Today"] {
            ui::with(|m| {
                m.messages.set_vec(
                    (0..20)
                        .map(|i| {
                            let mut it = if i == 15 { item(i, long) } else { item(i, &short(i)) };
                            if i == 16 {
                                it.day = day.into();
                            }
                            it
                        })
                        .collect::<Vec<_>>(),
                )
            });
            w.set_last_read_id("".into());
            w.set_stick_bottom(true);
            draw();
            for (step, id) in [("line", "$e15"), ("gone", ""), ("again", "$e15")] {
                w.set_last_read_id(id.into());
                w.set_last_read_seen(false);
                draw();
                let a = find(long).expect("the long message is drawn");
                let b = find(&short(16)).expect("the next message is drawn");
                eprintln!("{day:?} {step}: {a:?} {b:?}");
                assert!(a.0 + a.1 <= b.0 + 1.0, "{day:?} {step}: the next message covers the long one: {a:?} {b:?}");
            }
        }
        // Far out of view when it grows (as a message decrypted or edited
        // well up the room does), then scrolled to.
        ui::with(|m| m.messages.set_vec((0..200).map(|i| item(i, &short(i))).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        draw();
        ui::with(|m| m.messages.set_row_data(20, item(20, long)));
        draw();
        w.set_jump_id("$e20".into());
        draw();
        let grown = find(long).expect("the grown message is drawn");
        let next = find(&short(21)).expect("the next message is drawn");
        eprintln!("far: {grown:?} {next:?}");
        assert!(grown.0 + grown.1 <= next.0 + 1.0, "far: the grown message runs under the next: {grown:?} {next:?}");
    }

    #[test]
    fn a_long_screenshot_has_a_preview() {
        let img = image::RgbaImage::from_pixel(60, 20_000, image::Rgba([10, 20, 30, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        assert!(decode(&png, 720, 600, false).is_some(), "a 60×20000 picture got no preview");
    }

    #[test]
    fn go_to_takes_the_pages_the_files_search_fetched() {
        let item = |i: usize| HistoryItem {
            bot: false,
            event_id: OwnedEventId::try_from(format!("$e{i}")).unwrap(),
            sender: OwnedUserId::try_from("@a:x").unwrap(),
            sender_name: None,
            sender_avatar: None,
            body: String::new(),
            ts: MilliSecondsSinceUnixEpoch(i.try_into().unwrap()),
            reply_to: None,
            media: None,
            edited: false,
            notice: false,
            member: None,
            thread: None,
            pills: Vec::new(),
            shield: None,
            details: Vec::new(),
            dev_only: false,
            poll: None,
        };
        // Five pages of ten, newest first: page 0 holds $e40..$e49.
        let walked: Vec<timeline::Page> = (0..5)
            .map(|p| timeline::Page { items: (40 - p * 10..50 - p * 10).map(item).collect(), reactions: vec![], older: Some(format!("t{p}")), gone: vec![], votes: vec![] })
            .collect();
        // The room has $e35.. loaded: page 1 joins on, down to $e12's page 3.
        let list: Vec<HistoryItem> = (35..50).map(item).collect();
        assert_eq!(walked_span(&walked, &list, &item(12).event_id), Some((1, 3)));
        assert_eq!(walked_span(&walked, &list, &item(3).event_id), Some((1, 4)));
        // Not seen by the search, or nothing loaded that it saw: asked for.
        assert_eq!(walked_span(&walked, &list, &item(99).event_id), None);
        assert_eq!(walked_span(&walked, &(60..70).map(item).collect::<Vec<_>>(), &item(12).event_id), None);
    }

    #[test]
    fn go_to_from_the_room_panel_on_a_phone() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(380.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_pane(2);
        w.set_current_room("!r:x.org".into());
        let item = |i: usize| MessageItem { id: format!("$e{i}").into(), name: "Someone".into(), body: format!("message {i} with a few words in it").into(), notice: true, ..Default::default() };
        ui::with(|m| m.messages.set_vec((0..200).map(item).collect::<Vec<_>>()));
        w.set_stick_bottom(true);
        let settle = || {
            for _ in 0..6 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        w.set_room_info_open(true);
        settle();
        // As Go to does it: the panel closes, then the message is marked.
        w.set_room_info_open(false);
        w.set_jump_id("".into());
        settle();
        w.set_jump_id("$e30".into());
        settle();
        let shown = |label: &str| {
            ElementHandle::find_by_element_type_name(&w, "TextInput")
                .chain(ElementHandle::find_by_element_type_name(&w, "Text"))
                .find(|t| t.accessible_label().as_deref() == Some(label) || t.accessible_value().as_deref() == Some(label))
                .map(|t| t.absolute_position().y)
        };
        let y = shown("message 30 with a few words in it").expect("build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the message is drawn");
        assert!((0.0..700.0).contains(&y), "the message is in view ({y})");
        // Rows above it grow (pictures loading): it stays in view.
        ui::with(|m| {
            for i in 0..30 {
                let mut r = m.messages.row_data(i).unwrap();
                r.body = format!("message {i} with a few words in it\nand\nmore\nlines").into();
                m.messages.set_row_data(i, r);
            }
        });
        settle();
        let y = shown("message 30 with a few words in it").unwrap();
        assert!((0.0..700.0).contains(&y), "still in view after the rows above it grew ({y})");
        // Long after, pictures below it load (taller rows): it stays put.
        i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(20));
        settle();
        ui::with(|m| {
            for i in 31..200 {
                let mut r = m.messages.row_data(i).unwrap();
                r.body = format!("message {i} with a few words in it\nand\nmore\nlines\nstill\nmore").into();
                m.messages.set_row_data(i, r);
            }
        });
        settle();
        let after = shown("message 30 with a few words in it").unwrap();
        assert!((after - y).abs() < 40.0, "moved when the rows below it grew ({y} → {after})");
    }

    /// The room's files: Media as a grid of tiles, a few to a row and none
    /// on top of another, under its month; Files as a list.
    #[test]
    fn room_files_show_as_media_and_files() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle};
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(1200.0, 2000.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        w.set_room_info_open(true);
        w.set_files_shown(true);
        let item = |i: usize, kind: &str| FileItem { id: format!("$f{i}").into(), name: format!("file-{i}").into(), kind: kind.into(), ..Default::default() };
        let section = |title: &str, items: Vec<FileItem>| FileSection { title: title.into(), items: ModelRc::new(VecModel::from(items)) };
        w.set_media_sections(ModelRc::new(VecModel::from(vec![section("November 2026", (0..7).map(|i| item(i, "IMG")).collect())])));
        w.set_file_sections(ModelRc::new(VecModel::from(vec![section("October 2026", vec![item(9, "FILE")])])));
        slint::platform::update_timers_and_animations();
        assert!(ElementHandle::find_by_accessible_label(&w, "November 2026").count() > 0, "no month");
        let tiles: Vec<(f32, f32, f32)> = (0..7)
            .filter_map(|i| {
                let t = ElementHandle::find_by_accessible_label(&w, &format!("file-{i}")).find(|e| e.accessible_role() == Some(AccessibleRole::Button))?;
                Some((t.absolute_position().x, t.absolute_position().y, t.size().width))
            })
            .collect();
        assert_eq!(tiles.len(), 7, "{tiles:?}");
        let per_row = tiles.iter().filter(|t| t.1 == tiles[0].1).count();
        assert!((2..7).contains(&per_row), "{per_row} to a row: {tiles:?}");
        for (i, a) in tiles.iter().enumerate() {
            for b in &tiles[i + 1..] {
                assert!((a.0 - b.0).abs() >= a.2 || (a.1 - b.1).abs() >= a.2, "tiles overlap: {a:?} {b:?}");
            }
        }
        assert_eq!(ElementHandle::find_by_accessible_label(&w, "file-9").count(), 0, "a file on the Media tab");
        // One page and nothing older: no page buttons. An older page: they show.
        let button = |label: &str| ElementHandle::find_by_accessible_label(&w, label).count() > 0;
        assert!(!button("Older ›"));
        let pages = |p: FilesPage| ModelRc::new(VecModel::from(vec![p.clone(), p.clone(), p]));
        w.set_files_pages(pages(FilesPage { page: 1, older: true, older_loaded: false }));
        slint::platform::update_timers_and_animations();
        assert!(button("Older ›"), "can't look for older files");
        w.set_files_pages(pages(FilesPage { page: 2, older: true, older_loaded: true }));
        slint::platform::update_timers_and_animations();
        assert!(button("Older ›") && button("‹ Newer"), "no way to turn the page");
        assert!(ElementHandle::find_by_accessible_label(&w, "Page 2").count() > 0);
        // Each tile has its menu button, inside the tile's corner.
        let menus: Vec<_> = ElementHandle::find_by_accessible_label(&w, "More for this file").collect();
        assert_eq!(menus.len(), 7, "a menu on each tile");
        let (m, t) = (&menus[0], tiles[0]);
        assert!(m.absolute_position().x > t.0 && m.absolute_position().x + m.size().width <= t.0 + t.2 + 0.5, "menu outside its tile");
        w.set_files_tab(1);
        slint::platform::update_timers_and_animations();
        assert!(ElementHandle::find_by_accessible_label(&w, "file-9").count() > 0, "the Files tab doesn't list it");
        assert!(ElementHandle::find_by_accessible_label(&w, "October 2026").count() > 0);
    }

    /// In the real window: turning a page of room files goes back to the
    /// top of the list, not as far down the room info as it was.
    #[test]
    fn turning_a_files_page_goes_to_its_top() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(1200.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_current_room("!r:x.org".into());
        w.set_room_info_open(true);
        w.set_files_shown(true);
        let item = |i: usize| FileItem { id: format!("$f{i}").into(), name: format!("file-{i}").into(), kind: "IMG".into(), ..Default::default() };
        let section = |items: Vec<FileItem>| FileSection { title: "November 2026".into(), items: ModelRc::new(VecModel::from(items)) };
        w.set_media_sections(ModelRc::new(VecModel::from(vec![section((0..24).map(item).collect())])));
        let pages = |p: FilesPage| ModelRc::new(VecModel::from(vec![p.clone(), p.clone(), p]));
        w.set_files_pages(pages(FilesPage { page: 1, older: true, older_loaded: true }));
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        // Elements out of view aren't found: the heading is, until scrolled off.
        let heading = || ElementHandle::find_by_accessible_label(&w, "FILES").next();
        let at = heading().expect("build with SLINT_EMIT_DEBUG_INFO=1 to run window tests").absolute_position();
        for _ in 0..40 {
            w.window().dispatch_event(slint::platform::WindowEvent::PointerScrolled { position: slint::LogicalPosition::new(at.x + 20.0, 400.0), delta_x: 0.0, delta_y: -120.0 });
            settle();
        }
        assert!(heading().is_none_or(|h| h.absolute_position().y < 0.0), "didn't scroll the list's top away");
        w.set_files_pages(pages(FilesPage { page: 2, older: true, older_loaded: true }));
        settle();
        let y = heading().expect("the list's top is back in view").absolute_position().y;
        assert!(y >= -1.0 && y < 120.0, "the list's top isn't in view after turning ({y})");
    }

    #[test]
    fn avatars_are_cut_round_with_a_soft_edge() {
        let mut img = image::RgbaImage::from_pixel(64, 64, image::Rgba([200, 100, 50, 255]));
        round(&mut img);
        assert_eq!(img.get_pixel(0, 0).0[3], 0, "corner");
        assert_eq!(img.get_pixel(32, 32).0[3], 255, "middle");
        // Its edge, halfway down: all but solid (the pixel is a hair off centre).
        assert!(img.get_pixel(0, 32).0[3] >= 250, "edge midpoint");
        // Somewhere along the edge it's partly see-through (smoothed).
        assert!((0..64).any(|x| (1..255).contains(&img.get_pixel(x, 6).0[3])));
    }

    #[test]
    fn draws_svg_pictures_without_fetching() {
        // A file on this device named by the SVG isn't drawn (or read).
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="20" height="10">
            <rect width="20" height="10" fill="#ff0000"/>
            <image xlink:href="/etc/hostname" width="20" height="10"/>
            <image xlink:href="https://example.org/x.png" width="20" height="10"/></svg>"##;
        let px = decode(svg, 100, 100, false).unwrap();
        assert_eq!((px.width(), px.height()), (80, 40));
        let p = px.as_slice()[0];
        assert_eq!((p.r, p.g, p.b, p.a), (255, 0, 0, 255));
        // Squared for an avatar, and junk is still nothing.
        let sq = decode(svg, 32, 32, true).unwrap();
        assert_eq!((sq.width(), sq.height()), (32, 32));
        assert!(decode(b"not a picture", 100, 100, false).is_none());
    }

    #[test]
    fn reads_room_links() {
        assert_eq!(room_link("https://matrix.to/#/@amy:example.org"), Some(RoomLink::User("@amy:example.org".into())));
        assert_eq!(room_link("https://matrix.to/#/#rust:matrix.org"), Some(RoomLink::Room("#rust:matrix.org".into(), vec![])));
        assert_eq!(
            room_link("https://matrix.to/#/!abc:example.org?via=example.org&via=matrix.org"),
            Some(RoomLink::Room("!abc:example.org".into(), vec!["example.org".into(), "matrix.org".into()]))
        );
        assert_eq!(room_link("https://matrix.to/#/!abc:example.org/$ev?via=x.org"), Some(RoomLink::Room("!abc:example.org".into(), vec!["x.org".into()])));
        assert_eq!(room_link("https://example.org/page"), None);
    }

    #[test]
    fn previews_try_every_way() {
        let mxc = |s: &str| MediaSource::Plain(OwnedMxcUri::from(format!("mxc://other.org/{s}")));
        let media = |kind, thumbnail: Option<MediaSource>, mime: &str, size| timeline::Media {
            kind,
            source: mxc("file"),
            thumbnail,
            name: "x".into(),
            mime: Some(mime.into()),
            size: Some(size),
            width: None,
            height: None,
            linked: false,
            duration: None,
        };
        let ways = |m: &timeline::Media| preview_attempts(m).into_iter().map(|(s, px, p)| (media_address(&s).rsplit('/').next().unwrap().to_owned(), px, p)).collect::<Vec<_>>();
        // The sender's thumbnail, the server's, then the picture itself.
        assert_eq!(
            ways(&media(MediaKind::Image, Some(mxc("thumb")), "image/jpeg", 1000)),
            [("thumb".into(), None, Preview::Still), ("file".into(), Some(640), Preview::Still), ("file".into(), None, Preview::Still)]
        );
        // Too big to fetch whole: thumbnails only.
        assert_eq!(ways(&media(MediaKind::Image, None, "image/avif", 90 << 20)), [("file".into(), Some(640), Preview::Still)]);
        assert_eq!(ways(&media(MediaKind::Image, None, "image/gif", 1000))[0], ("file".into(), None, Preview::Animated));
        // A video without a poster: read a frame through the relay, else download it.
        assert_eq!(ways(&media(MediaKind::Video, None, "video/mp4", 1000)), [("file".into(), None, Preview::Remote), ("file".into(), None, Preview::Video)]);
        assert!(ways(&media(MediaKind::File, None, "application/pdf", 10)).is_empty());
    }

    #[test]
    fn menu_entries_keep_their_defaults() {
        let mut hidden = std::collections::BTreeSet::new();
        assert!(menu_entry_on(&hidden, "reply"));
        assert!(!menu_entry_on(&hidden, "source"));
        hidden.insert("reply".to_owned());
        hidden.insert("+source".to_owned());
        assert!(!menu_entry_on(&hidden, "reply"));
        assert!(menu_entry_on(&hidden, "source"));
    }

    #[test]
    fn repeated_joins_are_dropped() {
        use whisker_core::timeline::MemberChange;
        let item = |id: &str, who: &str, member: Option<(bool, bool)>| HistoryItem {
            bot: false,
            event_id: OwnedEventId::try_from(format!("${id}")).unwrap(),
            sender: OwnedUserId::try_from(format!("@{who}:x")).unwrap(),
            sender_name: None,
            sender_avatar: None,
            body: id.into(),
            ts: MilliSecondsSinceUnixEpoch::now(),
            reply_to: None,
            media: None,
            edited: false,
            notice: member.is_some(),
            member: member.map(|(joined, guessed)| MemberChange { user: OwnedUserId::try_from(format!("@{who}:x")).unwrap(), joined, guessed }),
            thread: None,
            pills: Vec::new(),
            shield: None,
            details: Vec::new(),
            dev_only: false,
            poll: None,
        };
        let mut msgs = vec![
            item("join1", "nully", Some((true, true))),
            item("join2", "nully", Some((true, true))),
            item("hi", "bob", None),
            item("bobjoin", "bob", Some((true, true))),
            item("left", "nully", Some((false, false))),
            item("join3", "nully", Some((true, true))),
            item("join4", "nully", Some((true, false))),
        ];
        drop_repeat_joins(&mut msgs);
        let left: Vec<&str> = msgs.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(left, ["join1", "hi", "left", "join3", "join4"]);
    }

    #[test]
    fn closest_member_first() {
        let m = |id: &str, name: &str| (OwnedUserId::try_from(id).unwrap(), name.to_owned());
        let list = [m("@zed:x", "Annabelle"), m("@bob:x", "Bob Ann"), m("@ann:x", "Ann"), m("@xan:x", "Roxanne"), m("@q:x", "Quinn")];
        let names: Vec<String> = best_members(&list, "ann").into_iter().map(|x| x.1).collect();
        assert_eq!(names, ["Ann", "Annabelle", "Bob Ann", "Roxanne"]);
        assert_eq!(best_members(&list, "zed")[0].1, "Annabelle");
    }

    #[test]
    fn test_replies_are_short() {
        assert_eq!(short_reply("<think>long\nthoughts</think>\n\nHi  there!"), "Hi there!");
        assert_eq!(short_reply(&"a".repeat(400)).chars().count(), 301);
    }

    #[test]
    fn last_words() {
        assert_eq!(last_word("hi @bo"), "@bo");
        assert_eq!(last_word("x :cat"), ":cat");
        assert_eq!(last_word("é😀"), "é😀");
        assert_eq!(last_word("a\n@z"), "@z");
    }

    #[test]
    fn login_names() {
        assert_eq!(split_login("anoncat.gleeze.com", "nully"), ("anoncat.gleeze.com".into(), "nully".into()));
        assert_eq!(split_login("anoncat.gleeze.com", " @nully "), ("anoncat.gleeze.com".into(), "nully".into()));
        assert_eq!(split_login("anoncat.gleeze.com", "@bob:matrix.org"), ("matrix.org".into(), "bob".into()));
        assert_eq!(split_login("", "bob:example.com"), ("example.com".into(), "bob".into()));
        // A server given as an exact address is the one used.
        assert_eq!(split_login("http://127.0.0.1:6167", "@tester:localhost"), ("http://127.0.0.1:6167".into(), "tester".into()));
        assert_eq!(split_login("example.org:8448", "@bob:example.org"), ("example.org:8448".into(), "bob".into()));
    }

    #[test]
    fn rooms_move_within_their_part() {
        use spaces::Section::*;
        let row = |id: &str, header: bool, space: bool, section, parent: Option<&str>| RoomShape { id: id.into(), header, space, section, parent: parent.map(Into::into) };
        let rows = vec![
            row("§s", true, false, Spaces, None),
            row("pets", false, true, Spaces, None),
            row("cats", false, false, Spaces, Some("pets")),
            row("dogs", false, false, Spaces, Some("pets")),
            row("work", false, true, Spaces, None),
            row("§p", true, false, People, None),
            row("ann", false, false, People, None),
            row("bob", false, false, People, None),
            row("§r", true, false, Rooms, None),
            row("loose", false, false, Rooms, None),
        ];
        // Down one row, onto the next person: after them.
        assert_eq!(move_target(&rows, 6, Some(58.0), 0), Some((7, true)));
        // Too far, into Rooms: stays.
        assert_eq!(move_target(&rows, 7, Some(120.0), 0), None);
        // A space dropped on a room inside another space goes next to that space.
        assert_eq!(move_target(&rows, 4, Some(-100.0), 0), Some((1, false)));
        // A space's room only moves among that space's rooms.
        assert_eq!(move_target(&rows, 2, None, 1), Some((3, true)));
        assert_eq!(move_target(&rows, 2, None, -1), None);
        assert_eq!(move_target(&rows, 7, None, -1), Some((6, false)));
    }
}


/// The words an account can say its own way, for its Writing style tab:
/// laughter, "ok", "thanks", "yeah", then [`writing::WORD_FAMILIES`].
fn style_words(own: Option<&writing::Style>) -> Vec<StyleWord> {
    let row = |key: &str, label: &str, choices: &[&str], pick: Option<&str>| StyleWord {
        key: s(key),
        label: s(label),
        index: pick.and_then(|p| choices.iter().position(|c| *c == p)).unwrap_or(0) as i32,
        choices: ModelRc::new(VecModel::from(choices.iter().map(s).collect::<Vec<_>>())),
    };
    let mut rows = vec![
        row("laugh", "Laughs as", &writing::LAUGHS, own.and_then(|o| o.laugh.as_deref())),
        row("ok", "Says ok as", &writing::OKS, own.and_then(|o| o.ok.as_deref())),
        row("thanks", "Says thanks as", &writing::THANKS, own.and_then(|o| o.thanks.as_deref())),
        row("yes", "Says yes as", &writing::YESES, own.and_then(|o| o.yes.as_deref())),
    ];
    rows.extend(writing::WORD_FAMILIES.iter().map(|(k, label, choices)| row(k, label, choices, own.and_then(|o| o.picks.get(*k)).map(String::as_str))));
    rows
}
