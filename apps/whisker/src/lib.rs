//! Whisker GUI. The Slint UI runs on the main thread; all Matrix work runs
//! on a tokio runtime and pushes results back with `invoke_from_event_loop`.
#![recursion_limit = "256"]

mod ctl;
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
    /// What last went wrong with an account, until it syncs: shown above
    /// the room list (see `Ctl::show_account_problem`).
    failed: HashMap<AccountId, String>,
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
#[cfg(not(any(windows, target_os = "android")))]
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
#[cfg(not(any(windows, target_os = "android")))]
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

    /// Changes settings with `f`, saves them, and shows and applies the
    /// result (see [`apply_prefs`]).
    fn change(&self, f: impl FnOnce(&mut AppSettings)) {
        let prefs = {
            let mut prefs = self.settings.lock().unwrap();
            f(&mut prefs);
            prefs.clone()
        };
        self.save_settings();
        apply_prefs_core(&self.mgr, &prefs);
        self.ui(move |u| apply_prefs(&u, &prefs));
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

}

/// What settings show in the window, set from `prefs`: at start, and
/// after each change made through `Ctl::change` (one place, so a setting
/// can't be shown one way at start and another once changed).
fn apply_prefs(ui: &AppWindow, prefs: &AppSettings) {
    let p = ui.global::<Prefs>();
    p.set_show_events(prefs.show_events);
    p.set_show_hidden(prefs.show_hidden);
    p.set_collapse_notices(prefs.collapse_notices);
    p.set_boxes_on_tap(prefs.boxes_on_tap);
    p.set_quiet_counts(prefs.quiet_counts);
    p.set_allow_screenshots(prefs.allow_screenshots);
    #[cfg(target_os = "android")]
    droid::allow_screenshots(prefs.allow_screenshots);
    p.set_utc_times(prefs.utc_times);
    p.set_typst(prefs.typst);
    p.set_forward_as_is(prefs.forward_as_is);
    p.set_forward_confirm(prefs.forward_confirm);
    p.set_twin_keys(prefs.twin_keys);
    p.set_auto_update(prefs.auto_update);
    p.set_dev_mode(prefs.developer_mode);
    p.set_notify_level(prefs.notify_level);
    p.set_key_sharing(prefs.key_sharing.clamp(0, 2));
    p.set_link_previews(prefs.link_previews.clamp(0, 2));
    ui.set_rooms_hidden(prefs.rooms_hidden);
    p.set_media_cache_mb(prefs.media_cache_mb.clamp(20, 4000));
    p.set_media_in_vault(prefs.media_in_vault);
    p.set_send_typing(prefs.send_typing);
    p.set_send_reads(prefs.send_reads);
    #[cfg(target_os = "android")]
    picker::set_choice(prefs.picker_grid);
    p.set_voice_messages(prefs.voice_messages);
    p.set_voice_calls(prefs.voice_calls && voice::available());
    p.set_change_voice(prefs.change_voice);
    p.set_large_videos(prefs.large_videos);
    // Only when it changes: turning it on checks the draft.
    if p.get_spell_check() != prefs.spell_check {
        p.set_spell_check(prefs.spell_check);
        spell_marks::set_on(ui, prefs.spell_check);
    }
    p.set_light_fixes(prefs.light_fixes);
    p.set_unify_writing(prefs.unify_writing);
    p.set_link_posters(prefs.link_posters);
    p.set_security_notes(prefs.security_notes);
    p.set_ask_file_servers(prefs.ask_file_servers);
    p.set_ask_room_servers(prefs.ask_room_servers);
    show_upload_prefs(&p, &prefs.upload);
    p.set_youtube_here(!prefs.invidious.trim().is_empty() && whisker_core::link_preview::invidious_base(&prefs.invidious).is_ok());
}

/// What settings change in how the app works, beyond the window (see
/// [`apply_prefs`]).
fn apply_prefs_core(mgr: &AccountManager, prefs: &AppSettings) {
    use std::sync::atomic::Ordering::Relaxed;
    UTC_TIMES.store(prefs.utc_times, Relaxed);
    ui::LARGE_VIDEOS.store(prefs.large_videos, Relaxed);
    mgr.set_key_sharing(prefs.key_sharing.clamp(0, 2) as u8);
    mgr.set_media_cache_limit(prefs.media_cache_mb.clamp(20, 4000) as u64 * 1024 * 1024);
    mgr.set_media_in_vault(prefs.media_in_vault);
    mgr.set_reads_to_everyone(prefs.send_reads);
    whisker_core::media_fetch::set_ask_file_servers(prefs.ask_file_servers);
    whisker_core::media_fetch::set_ask_room_servers(prefs.ask_room_servers);
}

/// Accounts as rows for picking one (UI thread only).
fn account_items(accounts: &[AccountSummary], px: &ui::PixelCache) -> Vec<AccountItem> {
    ui::with(|m| accounts.iter().map(|a| account_item(m, a, px, false, 0)).collect()).unwrap_or_default()
}

/// One account's row: with its tags and unread count for the account
/// list, without for pickers.
fn account_item(m: &mut ui::Models, a: &AccountSummary, px: &ui::PixelCache, tags: bool, unread: u64) -> AccountItem {
    let (initial, hue) = initial_hue(&a.display_name);
    AccountItem {
        id: s(a.id.to_string()),
        name: s(&a.display_name),
        user_id: s(&a.user_id),
        tags: s(if tags { a.tags.iter().cloned().collect::<Vec<_>>().join(", ") } else { String::new() }),
        is_agent: a.kind == AccountKind::Agent,
        initial,
        hue,
        avatar: m.avatar(&a.avatar, px),
        unread: unread.min(999) as i32,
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

/// The models whose names contain what's typed (`q`); all of them when
/// nothing is, or when the exact name of one was picked.
fn matching(all: &[String], q: &str) -> Vec<SharedString> {
    let q = q.trim().to_lowercase();
    if q.is_empty() || all.iter().any(|m| m.to_lowercase() == q) {
        all.iter().map(s).collect()
    } else {
        all.iter().filter(|m| m.to_lowercase().contains(&q)).map(s).collect()
    }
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
    ui.global::<Prefs>().set_app_version(s(whisker_core::update::current()));
    // Whisker's own picture, for the screen that asks for the passphrase.
    if let Some(logo) = decode(include_bytes!("../assets/icon.png"), 192, 192, false) {
        ui.global::<Prefs>().set_logo(Image::from_rgba8(logo));
    }
    ui.set_voice_available(voice::available());
    apply_prefs(&ui, &prefs);
    apply_prefs_core(&mgr, &prefs);
    // Typed and dragged values: set once here (set again as they change,
    // they'd move the cursor or fight the slider).
    ui.global::<Player>().set_volume(prefs.volume.clamp(1, 100));
    ui::VOLUME.store(prefs.volume.clamp(1, 100) as u32, std::sync::atomic::Ordering::Relaxed);
    ui.global::<Prefs>().set_clear_command(s(&prefs.clear_command));
    ui.global::<Prefs>().set_invidious(s(&prefs.invidious));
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
    {
        let c = ctl.clone();
        ui.on_load_accounts_again(move || {
            let c2 = c.clone();
            c.spawn(async move { c2.load_accounts_again().await });
        });
    }
    {
        let c = ctl.clone();
        let w = ui.as_weak();
        ui.on_send(move |t| {
            let Some(u) = w.upgrade() else { return };
            // Read now, not once it's this message's turn.
            let seen = ctl::OnScreen { room: u.get_current_room().into(), editing: u.get_editing().into(), reply_to: u.get_reply_to().into() };
            let c2 = c.clone();
            c.spawn(async move { c2.send(t.into(), seen).await });
        });
    }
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
        ui.on_set_pq_off(move |off| {
            let c2 = c.clone();
            c.spawn(async move { c2.set_pq_off(off).await });
        });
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

    /// An AI's page has tabs like an account's, its writing style among them.
    #[test]
    fn an_ais_page_has_its_writing_style() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(900.0, 9000.0));
        w.show().unwrap();
        w.set_agent_form(AgentForm { account: "7".into(), ..AgentForm::default() });
        w.set_account_form(AccountForm { id: "7".into(), is_agent: true, style_mode: 2, ..AccountForm::default() });
        w.set_screen(2);
        w.set_nav_selected("ai:7".into());
        let settle = || {
            for _ in 0..4 {
                slint::platform::update_timers_and_animations();
                let _ = ElementHandle::find_by_element_type_name(&w, "Text").count();
            }
        };
        settle();
        let text = |t: &str| ElementHandle::find_by_element_type_name(&w, "Text").any(|e| e.accessible_label().as_deref() == Some(t));
        assert!(text("AI API"), "build with SLINT_EMIT_DEBUG_INFO=1 to run window tests; the AI page opens on Model");
        assert!(!text("Behaviour") && !text("Habits") && !text("Who can give it orders"), "other tabs' cards are hidden");
        for (tab, shows) in [("Character", "Behaviour"), ("Writing style", "Habits"), ("Permissions", "Who can give it orders"), ("Model", "AI API")] {
            let t = ElementHandle::find_by_element_type_name(&w, "Text").find(|e| e.accessible_label().as_deref() == Some(tab)).expect("the tab");
            let (at, size) = (t.absolute_position(), t.size());
            let pos = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
            w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: pos, button: slint::platform::PointerEventButton::Left });
            w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: pos, button: slint::platform::PointerEventButton::Left });
            settle();
            assert!(text(shows), "the {tab} tab shows {shows}");
        }
        w.set_ai_tab("writing".into());
        settle();
        for t in ["Your own rules", "Try it"] {
            assert!(text(t), "{t} is on the AI's Writing style tab");
        }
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

    /// A touchpad scrolls in many small steps, and drags by a tap, then a
    /// press that moves.
    #[test]
    fn the_picture_viewer_works_with_a_touchpad() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::{PointerEventButton, WindowEvent};
        i_slint_backend_testing::init_no_event_loop();
        let w = AppWindow::new().unwrap();
        ui::install(&w);
        w.window().set_size(slint::LogicalSize::new(800.0, 700.0));
        w.show().unwrap();
        w.set_screen(1);
        w.set_viewer_image(slint::Image::from_rgba8(slint::SharedPixelBuffer::new(400, 300)));
        w.set_viewer_open(true);
        let at = |x: f32, y: f32| slint::LogicalPosition::new(x, y);
        let settle = |ms: u64| {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        };
        let picture = || ElementHandle::find_by_element_id(&w, "AppWindow::viewer-picture").next().expect("the picture is drawn");
        let send = |e: WindowEvent| w.window().dispatch_event(e);
        let scroll = |dx: f32, dy: f32| send(WindowEvent::PointerScrolled { position: at(400.0, 350.0), delta_x: dx, delta_y: dy });
        let press = |p| send(WindowEvent::PointerPressed { position: p, button: PointerEventButton::Left });
        let release = |p| send(WindowEvent::PointerReleased { position: p, button: PointerEventButton::Left });
        settle(0);
        let whole = picture().size().width;
        let zoom = || picture().size().width / whole;

        // Sixty steps of a pixel are one notch of a wheel, not sixty.
        (0..60).for_each(|_| scroll(0.0, 1.0));
        assert!((zoom() - 1.15).abs() < 0.02, "small steps zoomed to {}", zoom());
        // Sideways, with a little up or down in it, isn't a zoom.
        (0..20).for_each(|_| scroll(6.0, -1.0));
        assert!((zoom() - 1.15).abs() < 0.02, "sideways zoomed to {}", zoom());
        scroll(0.0, -60.0);
        assert!((zoom() - 1.0).abs() < 0.02, "a notch back: {}", zoom());

        // A double tap zooms; its first tap doesn't close the picture.
        let mid = at(400.0, 350.0);
        for _ in 0..2 {
            press(mid);
            settle(40);
            release(mid);
            settle(80);
        }
        settle(500);
        assert!(w.get_viewer_open(), "the first tap closed it");
        assert!((zoom() - 2.5).abs() < 0.02, "a double tap: {}", zoom());

        // Tap and drag: it moves, and stays zoomed when let go.
        let before = picture().absolute_position().x;
        press(mid);
        settle(40);
        release(mid);
        settle(80);
        press(mid);
        for i in 1..=10 {
            send(WindowEvent::PointerMoved { position: at(400.0 + 5.0 * i as f32, 350.0) });
            settle(16);
        }
        release(at(450.0, 350.0));
        settle(500);
        assert!((zoom() - 2.5).abs() < 0.02, "letting go undid the zoom: {}", zoom());
        assert!((picture().absolute_position().x - before - 50.0).abs() < 1.0, "it follows the finger");

        // One tap still closes a picture that isn't zoomed.
        w.set_viewer_open(false);
        settle(1000);
        w.set_viewer_open(true);
        settle(1000);
        press(mid);
        release(mid);
        settle(500);
        assert!(!w.get_viewer_open(), "a tap closes it");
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
