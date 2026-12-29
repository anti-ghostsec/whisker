//! UI-thread side: the long-lived list models and image caches.
//!
//! The lists are created once and updated in place (append, replace one
//! row, remove one row) instead of being rebuilt on every event, which keeps
//! scrolling smooth and stops the scroll position jumping.

use crate::format;
use crate::{AccountItem, AppWindow, Block, EmoteItem, ForwardItem, MessageItem, PollOption, ReactionChip, Reader, RoomItem};
use matrix_sdk::ruma::OwnedMxcUri;
use slint::{Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use whisker_core::timeline::{HistoryItem, MediaKind};

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;
/// An animation: its frames, and how long each shows (ms).
pub type Frames = (Arc<Vec<Pixels>>, u32);

/// Developer mode: lines of a room event's changes shown under it (the
/// rest behind "Show N more changes").
const DETAIL_LINES: usize = 8;

/// Most frames kept of one animation. A longer one keeps every second
/// (fourth, …) frame instead, shown for longer, so it still plays to the end.
const MAX_FRAMES: usize = 150;
/// Most frames read from one file, so a few bytes can't keep it busy.
const MAX_FRAMES_READ: usize = 5000;

/// The frames of an animated GIF or WebP, shrunk to fit; `None` for still
/// pictures (and anything that isn't one of those).
pub fn decode_frames(bytes: &[u8], max_w: u32, max_h: u32) -> Option<Frames> {
    use image::{AnimationDecoder, ImageDecoder};
    let cursor = std::io::Cursor::new(bytes);
    // The canvas size is read first: a few bytes can claim a huge one, and
    // every frame is that big before it's shrunk.
    let fits = |(w, h): (u32, u32)| w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_FRAME_AREA;
    let frames: Box<dyn Iterator<Item = image::ImageResult<image::Frame>>> = if bytes.starts_with(b"GIF8") {
        let d = image::codecs::gif::GifDecoder::new(cursor).ok()?;
        if !fits(d.dimensions()) {
            return None;
        }
        Box::new(d.into_frames())
    } else if bytes.get(8..12) == Some(b"WEBP") {
        let d = image::codecs::webp::WebPDecoder::new(cursor).ok()?;
        if !d.has_animation() || !fits(d.dimensions()) {
            return None;
        }
        Box::new(d.into_frames())
    } else {
        return None;
    };
    // One frame at a time, shrunk as it comes, so only the small copies pile
    // up. Every `step`th frame is kept: when MAX_FRAMES are kept, every
    // second one goes and `step` doubles.
    let mut out: Vec<Pixels> = Vec::new();
    let (mut step, mut read, mut total_ms) = (1usize, 0usize, 0u64);
    for f in frames.take(MAX_FRAMES_READ) {
        // A broken frame ends it: the ones before it still play.
        let Ok(f) = f else { break };
        let (num, den) = f.delay().numer_denom_ms();
        // Browsers treat very short delays as 100 ms; so do we.
        total_ms += u64::from(num.checked_div(den).filter(|ms| *ms > 10).unwrap_or(100));
        read += 1;
        if (read - 1) % step != 0 {
            continue;
        }
        if out.len() == MAX_FRAMES {
            out = out.into_iter().step_by(2).collect();
            step *= 2;
            if (read - 1) % step != 0 {
                continue;
            }
        }
        let img = image::DynamicImage::ImageRgba8(f.into_buffer());
        let img = if img.width() > max_w || img.height() > max_h { img.resize(max_w, max_h, image::imageops::FilterType::Triangle) } else { img };
        let img = img.to_rgba8();
        out.push(Pixels::clone_from_slice(img.as_raw(), img.width(), img.height()));
    }
    if out.len() < 2 {
        return None;
    }
    // Each kept frame stands for `step` of the file's, so the whole thing
    // takes as long as it should.
    let ms = u32::try_from(total_ms / read as u64 * step as u64).unwrap_or(u32::MAX).max(10);
    Some((Arc::new(out), ms))
}

/// Biggest animation canvas decoded (pixels): 4096 × 4096.
const MAX_FRAME_AREA: u64 = 4096 * 4096;
/// Sound level for videos and audio, 0–100 (see `Player.volume`).
/// The video in the window (re)starting: with no picture up yet it shows
/// "Loading" right away; with one (a seek, a pause, sound turned on) that
/// picture stays, and "Loading" comes only if the new one is slow, so a
/// seek doesn't flash the spinner. `waiting` says whether the start is still
/// on and has shown nothing yet.
pub fn video_starting(ui: &slint::Weak<crate::AppWindow>, waiting: impl Fn() -> bool + Send + 'static) {
    use slint::ComponentHandle;
    let _ = ui.upgrade_in_event_loop(|u| {
        let p = u.global::<crate::Player>();
        p.set_playing(true);
        if p.get_frame().size().width == 0 {
            p.set_loading(true);
        }
    });
    let ui = ui.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        if waiting() {
            let _ = ui.upgrade_in_event_loop(|u| u.global::<crate::Player>().set_loading(true));
        }
    });
}

pub static VOLUME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);

pub fn volume() -> u32 {
    VOLUME.load(std::sync::atomic::Ordering::Relaxed).min(100)
}

/// How much a sound level (0–100) scales the sound by. Ears hear loudness
/// on a log scale: a straight `level / 100` put almost all of the change in
/// the bottom few percent (5% was only 26 dB down). This spreads 50 dB
/// evenly over the slider instead, so each step sounds about the same.
pub fn gain(level: u32) -> f64 {
    match level.min(100) {
        0 => 0.0,
        100 => 1.0,
        l => 10f64.powf(-50.0 * (1.0 - f64::from(l) / 100.0) / 20.0),
    }
}

pub type PixelCache = Arc<Mutex<HashMap<OwnedMxcUri, Option<Pixels>>>>;

pub struct Models {
    pub accounts: Rc<VecModel<AccountItem>>,
    pub rooms: Rc<VecModel<RoomItem>>,
    pub messages: Rc<VecModel<MessageItem>>,
    /// The thread open in the side panel.
    pub thread: Rc<VecModel<MessageItem>>,
    /// Rooms offered by the "Forward to…" dialog.
    pub forward: Rc<VecModel<ForwardItem>>,
    avatar_images: HashMap<OwnedMxcUri, Image>,
    /// Built message rows by event id, with a fingerprint of what they were
    /// built from. Reusing an unchanged row keeps it equal to the one on
    /// screen, so redrawing a room only touches rows that really changed.
    built: HashMap<String, (u64, MessageItem)>,
}

thread_local! {
    static MODELS: RefCell<Option<Models>> = const { RefCell::new(None) };
}

/// Creates the models and hands them to the window. Call once, on the UI thread.
pub fn install(w: &AppWindow) {
    let m = Models {
        accounts: Rc::new(VecModel::default()),
        rooms: Rc::new(VecModel::default()),
        messages: Rc::new(VecModel::default()),
        thread: Rc::new(VecModel::default()),
        forward: Rc::new(VecModel::default()),
        avatar_images: HashMap::new(),
        built: HashMap::new(),
    };
    w.set_accounts(ModelRc::from(m.accounts.clone()));
    w.set_rooms(ModelRc::from(m.rooms.clone()));
    w.set_messages(ModelRc::from(m.messages.clone()));
    w.set_forward_rooms(ModelRc::from(m.forward.clone()));
    w.set_thread_messages(ModelRc::from(m.thread.clone()));
    MODELS.with(|c| *c.borrow_mut() = Some(m));
}

pub fn with<R>(f: impl FnOnce(&mut Models) -> R) -> Option<R> {
    MODELS.with(|c| c.borrow_mut().as_mut().map(f))
}

impl Models {
    /// The avatar image for `mxc`, converted from cached pixels once.
    pub fn avatar(&mut self, mxc: &Option<OwnedMxcUri>, pixels: &PixelCache) -> Image {
        let Some(m) = mxc else { return Image::default() };
        if let Some(i) = self.avatar_images.get(m) {
            return i.clone();
        }
        match pixels.lock().unwrap().get(m) {
            Some(Some(p)) => {
                let img = Image::from_rgba8(p.clone());
                self.avatar_images.insert(m.clone(), img.clone());
                img
            }
            _ => Image::default(),
        }
    }

    pub fn clear(&mut self) {
        self.accounts.set_vec(Vec::new());
        self.rooms.set_vec(Vec::new());
        self.messages.set_vec(Vec::new());
        self.thread.set_vec(Vec::new());
        self.forward.set_vec(Vec::new());
        self.avatar_images.clear();
        self.built.clear();
    }
}

/// Replaces a list's rows, keeping every row that stays (so only new ones
/// get built and the list doesn't lose its scroll position). Rows can come
/// or go anywhere: older ones in front, newer after, the drawn window
/// moving, or one deleted from the middle (which used to redraw the whole
/// list and drop you back at the newest message). Only rows whose order
/// changed make it draw the list afresh.
pub fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>, same_key: impl Fn(&T, &T) -> bool) {
    // Where each shown row is among the new ones (None: it goes).
    let had: Vec<T> = (0..model.row_count()).filter_map(|i| model.row_data(i)).collect();
    let mut from = 0;
    let mut at: Vec<Option<usize>> = Vec::with_capacity(had.len());
    for o in &had {
        // Rows mostly keep their order: looked for from the last one found.
        let found = (from..rows.len()).find(|&j| same_key(o, &rows[j])).or_else(|| (0..from).find(|&j| same_key(o, &rows[j])));
        if let Some(j) = found {
            if j < from {
                return model.set_vec(rows);
            }
            from = j + 1;
        }
        at.push(found);
    }
    for i in (0..had.len()).rev() {
        if at[i].is_none() {
            model.remove(i);
        }
    }
    let kept: Vec<usize> = at.into_iter().flatten().collect();
    // The rows kept are in order: new ones go in around them.
    let mut next = kept.iter().peekable();
    for (j, r) in rows.into_iter().enumerate() {
        if next.peek() == Some(&&j) {
            next.next();
            if model.row_data(j).as_ref() != Some(&r) {
                model.set_row_data(j, r);
            }
        } else {
            model.insert(j, r);
        }
    }
}

pub fn index_of(model: &VecModel<MessageItem>, id: &str) -> Option<usize> {
    (0..model.row_count()).rev().find(|&i| model.row_data(i).is_some_and(|m| m.id == id))
}

pub fn s(x: impl AsRef<str>) -> SharedString {
    x.as_ref().into()
}

/// First letter (skipping a sigil) and a stable colour index.
pub fn initial_hue(name: &str) -> (SharedString, i32) {
    let trimmed = name.trim_start_matches(['@', '!', '#']);
    let initial = trimmed.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
    let hue = name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 8;
    (initial.into(), hue as i32)
}

thread_local! {
    static EMOJI: RefCell<HashMap<String, Image>> = RefCell::new(HashMap::new());
}

/// A reaction that's a picture rather than an emoji: its `mxc://` address.
pub fn custom_reaction(key: &str) -> Option<OwnedMxcUri> {
    key.starts_with("mxc://").then(|| OwnedMxcUri::from(key))
}

/// A message's custom emoji: (`:name:` as in its text, picture address).
/// They're kept with its mentions (see `HistoryItem::pills`).
pub fn custom_emoji(item: &HistoryItem) -> impl Iterator<Item = (&str, OwnedMxcUri)> {
    item.pills.iter().filter_map(|(n, u)| Some((n.as_str(), custom_reaction(u)?)))
}

/// When a message is nothing but custom emoji (up to 10), their pictures'
/// addresses in the order they're written.
pub fn only_custom_emoji(item: &HistoryItem) -> Option<Vec<OwnedMxcUri>> {
    let list: Vec<(&str, OwnedMxcUri)> = custom_emoji(item).collect();
    if list.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut rest = item.body.trim();
    while !rest.is_empty() {
        let (name, mxc) = list.iter().find(|(n, _)| rest.starts_with(n))?;
        out.push(mxc.clone());
        rest = rest[name.len()..].trim_start();
        if out.len() > 10 {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The colour picture for an emoji (decoded once), or an empty image when
/// there's none (the UI then falls back to the font).
pub fn emoji_image(emoji: &str) -> Image {
    EMOJI.with(|c| {
        if let Some(i) = c.borrow().get(emoji) {
            return i.clone();
        }
        let img = crate::emoji::picture(emoji)
            .and_then(|png| image::load_from_memory(png).ok())
            .map(|i| {
                let i = i.to_rgba8();
                Image::from_rgba8(Pixels::clone_from_slice(i.as_raw(), i.width(), i.height()))
            })
            .unwrap_or_default();
        c.borrow_mut().insert(emoji.to_owned(), img.clone());
        img
    })
}

/// The people a message names: its mentions, then full user ids written
/// in it (shown name, user id), each once.
pub fn people(item: &HistoryItem) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mentioned = item.pills.iter().filter(|(_, u)| u.starts_with('@'));
    let written = item.body.split(|c: char| c.is_whitespace() || "<>\"'(),;!?[]".contains(c)).map(|w| w.trim_end_matches(['.', ':'])).filter(|w| w.starts_with('@') && w.contains(':') && matrix_sdk::ruma::UserId::parse(*w).is_ok()).map(|w| (w.to_owned(), w.to_owned()));
    for (n, u) in mentioned.cloned().chain(written) {
        if !out.iter().any(|(_, o)| *o == u) {
            out.push((n, u));
        }
    }
    out
}

/// A message body as plain, selectable blocks (paragraphs, quotes, code,
/// headings). Mentions show as the name, like the rest of the text.
pub fn blocks(body: &str) -> ModelRc<Block> {
    blocks_with(body, &[])
}

/// [`blocks`], with the people a message mentions (shown name, user id)
/// made links where they're named (see [`format::styled_with`]).
pub fn blocks_with(body: &str, people: &[(String, String)]) -> ModelRc<Block> {
    let v: Vec<Block> = format::folded(body)
        .into_iter()
        .map(|(l, f)| {
            // Paragraphs and quotes: bold, italic, code and struck-out text
            // drawn so, and web links clickable.
            let (plain, rich) = match l.kind {
                format::Kind::Text | format::Kind::Quote => format::styled_with(&l.source, people),
                format::Kind::Heading => (format::styled(&l.source).0, None),
                _ => (l.source, None),
            };
            let rich = rich.and_then(|md| slint::StyledText::from_markdown(&md).ok());
            Block { kind: l.kind as i32, plain: s(&plain), linked: rich.is_some(), rich: rich.unwrap_or_default(), fold: f.fold as i32, outer: f.outer as i32, opens: f.opens as i32 }
        })
        .collect();
    ModelRc::new(VecModel::from(v))
}

/// Everything about one message row that isn't a Slint type, so it can be
/// prepared off the UI thread.
#[derive(Clone)]
pub struct MsgRow {
    pub item: HistoryItem,
    pub mine: bool,
    pub first: bool,
    pub day: String,
    pub reply: Option<(String, String)>,
    pub picture: Option<Pixels>,
    /// Its preview couldn't be loaded.
    pub picture_failed: bool,
    /// Why, when it's known.
    pub picture_error: String,
    /// Animated pictures: all frames.
    pub frames: Option<Frames>,
    /// People whose read receipt lands on this message: (name, avatar).
    /// (user id, name, avatar) of everyone who read up to here.
    pub readers: Vec<(String, String, Option<OwnedMxcUri>)>,
    /// Emoji reactions: (emoji, how many, one of them is ours, who).
    pub reactions: Vec<(String, usize, bool, String)>,
    /// A poll's answers and their count.
    pub poll: Option<PollView>,
    /// For a thread's first message: replies, and the newest one ("Bob: hi").
    pub thread: Option<(usize, String)>,
    pub trust: Trust,
    pub link_card: Option<LinkCard>,
    /// Ticked, to be deleted with the others ticked.
    pub checked: bool,
    /// Bookmarked (a small mark by its time).
    pub bookmarked: bool,
}

/// A poll as shown: (answer id, text, votes, picked by us) per answer.
#[derive(Debug, Clone, Hash)]
pub struct PollView {
    pub options: Vec<(String, String, usize, bool)>,
    pub voters: usize,
    pub ended: bool,
    pub disclosed: bool,
    pub can_end: bool,
    pub max: usize,
}

/// What's said under a poll: how many voted, and when results show.
fn poll_note(p: &PollView) -> String {
    let n = if p.voters == 1 { "1 vote".to_owned() } else { format!("{} votes", p.voters) };
    let voted = p.options.iter().any(|o| o.3);
    match (p.ended, p.disclosed) {
        (true, _) => format!("Ended · {n}"),
        (false, true) if p.max > 1 => format!("{n} · pick up to {}", p.max),
        (false, true) => n,
        (false, false) if voted => format!("{n} · results when it ends"),
        (false, false) => format!("{n} · results show when the poll ends"),
    }
}

/// A preview of a web link in a message.
#[derive(Debug, Clone, Default)]
pub struct LinkCard {
    pub url: String,
    pub site: String,
    pub title: String,
    pub description: String,
    pub picture: Option<Pixels>,
    pub video: bool,
    pub state: CardState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CardState {
    /// Not fetched: a tap on it loads it.
    #[default]
    Offer,
    Loading,
    Ready,
    /// Nothing to show (not drawn).
    Failed,
}

impl LinkCard {
    /// Whether a link gets a preview: web pages, not Matrix links (people,
    /// rooms), which open inside Whisker.
    pub fn wanted(url: &str) -> bool {
        let l = url.to_ascii_lowercase();
        (l.starts_with("https://") || l.starts_with("http://")) && !l.starts_with("https://matrix.to/")
    }

    fn host(&self) -> String {
        url::Url::parse(&self.url).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_owned())).unwrap_or_default()
    }
}

/// Whether you've verified someone (their cross-signing identity).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Trust {
    /// No keys to verify, or not looked up yet.
    #[default]
    Unknown,
    Unverified,
    Verified,
    /// Verified once, but their identity has changed since: a warning.
    Changed,
}

pub fn human_size(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.0} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// Settings → Larger videos: videos get twice the space (see [`picture_size`]).
pub static LARGE_VIDEOS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Size an image preview to fit 360×300, keeping its shape (a video's,
/// with larger videos on, 720×600).
pub fn picture_size(w: Option<u64>, h: Option<u64>, px: Option<&Pixels>, video: bool) -> (f32, f32) {
    let (w, h) = match (w, h, px) {
        (Some(w), Some(h), _) if w > 0 && h > 0 => (w as f32, h as f32),
        (_, _, Some(p)) => (p.width() as f32, p.height() as f32),
        _ => (320.0, 200.0),
    };
    let grow = if video && LARGE_VIDEOS.load(std::sync::atomic::Ordering::Relaxed) { 2.0 } else { 1.0 };
    let scale = (360.0 * grow / w).min(300.0 * grow / h).min(1.0);
    ((w * scale).max(60.0), (h * scale).max(40.0))
}

/// Rows kept built beyond the open room's (other rooms, threads).
const KEEP_ROWS: usize = 4000;

/// What a row shows, as a number: the same number, the same row (so it's
/// reused, not built again).
pub fn row_sig(r: &MsgRow, pixels: &PixelCache) -> u64 {
    use std::hash::{Hash, Hasher};
    let loaded = |m: &Option<OwnedMxcUri>| m.as_ref().is_some_and(|m| matches!(pixels.lock().unwrap().get(m), Some(Some(_))));
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{:?}", r.item).hash(&mut h);
    r.bookmarked.hash(&mut h);
    (r.checked, r.mine, r.first, r.picture_failed, &r.picture_error, &r.day, &r.reply, &r.readers, &r.reactions, &r.thread, r.trust, &r.poll).hash(&mut h);
    r.picture.as_ref().map(|p| (p.width(), p.height())).hash(&mut h);
    // Videos are sized by this setting.
    (r.item.media.as_ref().is_some_and(|m| m.kind == MediaKind::Video) && LARGE_VIDEOS.load(std::sync::atomic::Ordering::Relaxed)).hash(&mut h);
    r.frames.as_ref().map(|f| (f.0.len(), f.1)).hash(&mut h);
    // The time shown follows this setting.
    crate::UTC_TIMES.load(std::sync::atomic::Ordering::Relaxed).hash(&mut h);
    loaded(&r.item.sender_avatar).hash(&mut h);
    whisker_core::secure::was_sealed(&r.item.event_id).hash(&mut h);
    r.link_card.as_ref().map(|c| (c.state, &c.title, &c.description, c.picture.as_ref().map(|p| (p.width(), p.height())))).hash(&mut h);
    r.readers.iter().map(|x| loaded(&x.2)).collect::<Vec<_>>().hash(&mut h);
    r.reactions.iter().map(|x| loaded(&custom_reaction(&x.0))).collect::<Vec<_>>().hash(&mut h);
    custom_emoji(&r.item).map(|(_, m)| loaded(&Some(m))).collect::<Vec<_>>().hash(&mut h);
    h.finish()
}

impl Models {
    /// The row for `r`, reused from last time when nothing about it changed.
    pub fn message(&mut self, r: &MsgRow, pixels: &PixelCache) -> MessageItem {
        self.message_signed(r, row_sig(r, pixels), pixels)
    }

    /// [`Models::message`] with `r`'s [`row_sig`] worked out already (off
    /// the UI thread: for thousands of rows it's most of the work).
    pub fn message_signed(&mut self, r: &MsgRow, sig: u64, pixels: &PixelCache) -> MessageItem {
        let id = r.item.event_id.to_string();
        if let Some((_, item)) = self.built.get(&id).filter(|(old, _)| *old == sig) {
            return item.clone();
        }
        let item = self.build_message(r, pixels);
        self.built.insert(id, (sig, item.clone()));
        item
    }

    /// Many rows at once (a whole room). Rows kept from other rooms and
    /// views are let go only when there are a great many: dropping them all
    /// whenever the count passed a limit, as before, threw away a long
    /// room's own rows on every redraw, so each change rebuilt all of them.
    pub fn message_rows(&mut self, rows: &[MsgRow], sigs: &[u64], pixels: &PixelCache) -> Vec<MessageItem> {
        if self.built.len() > (rows.len() * 2).max(KEEP_ROWS) {
            let here: std::collections::HashSet<String> = rows.iter().map(|r| r.item.event_id.to_string()).collect();
            self.built.retain(|id, _| here.contains(id));
        }
        rows.iter().zip(sigs).map(|(r, sig)| self.message_signed(r, *sig, pixels)).collect()
    }

    fn build_message(&mut self, r: &MsgRow, pixels: &PixelCache) -> MessageItem {
        let name = r.item.sender_label().to_owned();
        let (initial, hue) = initial_hue(&name);
        // Shown before the server has it (see `Ctl::send`).
        let local = r.item.event_id.as_str().starts_with(whisker_core::timeline::LOCAL_ECHO);
        let (media, media_name, media_info, (pw, ph)) = match &r.item.media {
            Some(m) => (
                match m.kind {
                    MediaKind::Image => 1,
                    MediaKind::Video => 2,
                    MediaKind::Audio => 3,
                    MediaKind::File => 4,
                },
                m.name.clone(),
                [m.mime.clone(), m.size.map(human_size)].into_iter().flatten().collect::<Vec<_>>().join(" · "),
                picture_size(m.width, m.height, r.picture.as_ref(), m.kind == MediaKind::Video),
            ),
            None => (0, String::new(), String::new(), (0.0, 0.0)),
        };
        let (reply_name, reply_text) = r.reply.clone().unwrap_or_default();
        let readers: Vec<Reader> = r
            .readers
            .iter()
            .map(|(user, name, avatar)| {
                let (initial, hue) = initial_hue(name);
                Reader { user_id: s(user), name: s(name), initial, hue, avatar: self.avatar(avatar, pixels) }
            })
            .collect();
        MessageItem {
            id: s(r.item.event_id.as_str()),
            notice: r.item.notice,
            details: s(r.item.details.iter().take(DETAIL_LINES).cloned().collect::<Vec<_>>().join("\n")),
            more_details: r.item.details.len().saturating_sub(DETAIL_LINES) as i32,
            sender: s(r.item.sender.as_str()),
            name: s(&name),
            menu_name: s(short_name(&name)),
            body: s(&r.item.body),
            blocks: blocks_with(&r.item.body, &r.item.pills),
            people_names: ModelRc::new(VecModel::from(people(&r.item).iter().map(|(n, _)| s(n)).collect::<Vec<_>>())),
            people_ids: ModelRc::new(VecModel::from(people(&r.item).iter().map(|(_, u)| s(u)).collect::<Vec<_>>())),
            links: ModelRc::new(VecModel::from(format::links(&r.item.body).iter().map(s).collect::<Vec<_>>())),
            readers: ModelRc::new(VecModel::from(readers.iter().take(5).cloned().collect::<Vec<_>>())),
            all_readers: ModelRc::new(VecModel::from(readers)),
            more_readers: r.readers.len().saturating_sub(5) as i32,
            thread_replies: r.thread.as_ref().map_or(0, |t| t.0 as i32),
            thread_last: s(r.thread.as_ref().map(|t| t.1.as_str()).unwrap_or_default()),
            reactions: ModelRc::new(VecModel::from(
                r.reactions
                    .iter()
                    .map(|(key, n, mine, who)| {
                        // A custom emoji (Cinny and others send their own pictures).
                        let custom = custom_reaction(key);
                        let (name, picture) = match &custom {
                            Some(m) => ("custom emoji".to_owned(), self.avatar(&Some(m.clone()), pixels)),
                            None => (crate::emoji::describe(key).to_string(), emoji_image(key)),
                        };
                        ReactionChip { key: s(key), count: *n as i32, mine: *mine, who: s(who), name: s(name), picture, custom: custom.is_some() }
                    })
                    .collect::<Vec<_>>(),
            )),
            poll: r.poll.is_some(),
            poll_note: s(r.poll.as_ref().map(poll_note).unwrap_or_default()),
            poll_can_end: r.poll.as_ref().is_some_and(|p| p.can_end),
            poll_ended: r.poll.as_ref().is_some_and(|p| p.ended),
            poll_options: ModelRc::new(VecModel::from(
                r.poll
                    .as_ref()
                    .map(|p| {
                        // Counts only when they may be seen: always, or once it ended.
                        let show = p.disclosed || p.ended;
                        let most = p.options.iter().map(|o| o.2).max().unwrap_or(0);
                        p.options
                            .iter()
                            .map(|(id, text, n, mine)| PollOption {
                                id: s(id),
                                text: s(text),
                                count: *n as i32,
                                share: if show && p.voters > 0 { *n as f32 / p.voters as f32 } else { 0.0 },
                                mine: *mine,
                                show_count: show,
                                winner: p.ended && most > 0 && *n == most,
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            )),
            mine: r.mine,
            trust: match r.trust {
                Trust::Unknown | Trust::Unverified => 0,
                Trust::Verified => 1,
                Trust::Changed => 2,
            },
            shield: r.item.shield.map_or(0, |sh| if sh.red { 2 } else { 1 }),
            shield_text: s(r.item.shield.map(|sh| sh.message).unwrap_or_default()),
            time: if local { s("Sending…") } else { s(crate::fmt_time(r.item.ts)) },
            initial,
            hue,
            avatar: self.avatar(&r.item.sender_avatar, pixels),
            first: r.first,
            day: s(&r.day),
            faint: local || whisker_core::timeline::is_undecryptable(&r.item.body),
            bot: r.item.bot,
            bot_line: if r.item.bot { s(r.item.body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().chars().take(200).collect::<String>()) } else { s("") },
            edited: r.item.edited,
            sealed: whisker_core::secure::was_sealed(&r.item.event_id),
            checked: r.checked,
            bookmarked: r.bookmarked,
            reply_name: s(reply_name),
            reply_text: s(reply_text),
            media,
            caption: r.item.media.as_ref().is_some_and(|m| !m.linked)
                && whisker_core::timeline::is_caption(&r.item.body),
            media_name: s(media_name),
            media_info: s(media_info),
            picture: r.picture.as_ref().map(|p| Image::from_rgba8(p.clone())).unwrap_or_default(),
            picture_failed: r.picture_failed,
            picture_error: s(&r.picture_error),
            frames: ModelRc::new(VecModel::from(
                r.frames.as_ref().map(|f| f.0.iter().map(|p| Image::from_rgba8(p.clone())).collect::<Vec<_>>()).unwrap_or_default(),
            )),
            frame_ms: r.frames.as_ref().map_or(0, |f| f.1 as i32),
            // A message of only a few emoji shows them as big pictures.
            big_emoji: ModelRc::new(VecModel::from(
                (r.item.media.is_none() && !r.item.notice)
                    .then(|| {
                        crate::emoji::only_emoji(&r.item.body, 10)
                            .map(|list| list.iter().map(|e| emoji_image(e)).collect::<Vec<_>>())
                            .or_else(|| only_custom_emoji(&r.item).map(|l| l.into_iter().map(|m| self.avatar(&Some(m), pixels)).collect()))
                    })
                    .flatten()
                    .unwrap_or_default(),
            )),
            // Custom emoji in a message with other text too: Slint can't put
            // pictures inside a line of text, so they're shown under it.
            emotes: ModelRc::new(VecModel::from(
                (r.item.media.is_none() && only_custom_emoji(&r.item).is_none())
                    .then(|| custom_emoji(&r.item).map(|(n, m)| EmoteItem { name: s(n), picture: self.avatar(&Some(m), pixels) }).collect::<Vec<_>>())
                    .unwrap_or_default(),
            )),
            picture_width: pw,
            picture_height: ph,
            link_card: match r.link_card.as_ref().map(|c| c.state) {
                None | Some(CardState::Failed) => 0,
                Some(CardState::Offer) => 1,
                Some(CardState::Loading) => 2,
                Some(CardState::Ready) => 3,
            },
            link_url: s(r.link_card.as_ref().map(|c| c.url.as_str()).unwrap_or_default()),
            link_site: s(r.link_card.as_ref().map(|c| if c.site.is_empty() { c.host() } else { c.site.clone() }).unwrap_or_default()),
            link_title: s(r.link_card.as_ref().map(|c| c.title.as_str()).unwrap_or_default()),
            link_text: s(r.link_card.as_ref().map(|c| c.description.as_str()).unwrap_or_default()),
            link_picture: r.link_card.as_ref().and_then(|c| c.picture.as_ref()).map(|p| Image::from_rgba8(p.clone())).unwrap_or_default(),
            link_video: r.link_card.as_ref().is_some_and(|c| c.video),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn volume_steps_sound_even() {
        assert_eq!(super::gain(0), 0.0);
        assert_eq!(super::gain(100), 1.0);
        // Half way is half the range down (25 dB), not 6 dB.
        assert!((20.0 * super::gain(50).log10() + 25.0).abs() < 0.01);
        // Every step is quieter than the one above.
        assert!((1..100).all(|l| super::gain(l) < super::gain(l + 1)));
    }

    use super::*;

    #[test]
    fn gifs_animate() {
        use image::codecs::gif::{GifEncoder, Repeat};
        let mut bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut bytes);
            enc.set_repeat(Repeat::Infinite).unwrap();
            for shade in [0u8, 255] {
                let img = image::RgbaImage::from_pixel(40, 20, image::Rgba([shade, 0, 0, 255]));
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(50, 1))).unwrap();
            }
        }
        let (frames, ms) = decode_frames(&bytes, 20, 20).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(ms, 50);
        assert_eq!((frames[0].width(), frames[0].height()), (20, 10));
        // A long one plays to its end: frames are skipped evenly and the
        // rest shown for longer, so it lasts as long as it should.
        let mut long = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut long);
            for i in 0..400u32 {
                let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([(i % 256) as u8, (i / 256) as u8, 0, 255]));
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(30, 1))).unwrap();
            }
        }
        let (frames, ms) = decode_frames(&long, 20, 20).unwrap();
        assert!(frames.len() <= MAX_FRAMES && frames.len() > MAX_FRAMES / 2, "{} frames", frames.len());
        let last = frames.last().unwrap().as_bytes();
        assert!(last[1] == 1 && last[0] >= 128, "the last kept frame is from the end: {:?}", &last[..2]);
        let played = frames.len() as u32 * ms;
        assert!((11_500..=12_500).contains(&played), "plays for {played} ms, not 12 s");
        // A still picture isn't an animation.
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(4, 4).write_to(&mut png, image::ImageFormat::Png).unwrap();
        assert!(decode_frames(png.get_ref(), 20, 20).is_none());
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(10), "10 B");
        assert_eq!(human_size(2048), "2 KB");
        assert_eq!(picture_size(Some(1920), Some(1080), None, false), (360.0, 202.5));
        assert_eq!(picture_size(Some(100), Some(50), None, true), (100.0, 50.0));
    }

    /// Rows added or removed anywhere keep the ones already there; rows in
    /// another order replace the list. Either way it ends up as asked.
    #[test]
    fn sync_rows_adds_around_what_is_there() {
        let model = VecModel::<(i32, i32)>::default();
        let same = |a: &(i32, i32), b: &(i32, i32)| a.0 == b.0;
        let all = |m: &VecModel<(i32, i32)>| (0..m.row_count()).filter_map(|i| m.row_data(i)).collect::<Vec<_>>();
        sync_rows(&model, vec![(3, 0), (4, 0)], same);
        assert_eq!(all(&model), [(3, 0), (4, 0)]);
        // Older in front, one kept row changed.
        sync_rows(&model, vec![(1, 0), (2, 0), (3, 9), (4, 0)], same);
        assert_eq!(all(&model), [(1, 0), (2, 0), (3, 9), (4, 0)]);
        // Newer after.
        sync_rows(&model, vec![(1, 0), (2, 0), (3, 9), (4, 0), (5, 0)], same);
        assert_eq!(all(&model), [(1, 0), (2, 0), (3, 9), (4, 0), (5, 0)]);
        // Newest going (the window moving up), then oldest going and newer
        // coming (moving down), each keeping the rows that stay.
        let kept = |m: &VecModel<(i32, i32)>| m.row_data(1);
        sync_rows(&model, vec![(1, 0), (2, 0), (3, 9)], same);
        assert_eq!(all(&model), [(1, 0), (2, 0), (3, 9)]);
        sync_rows(&model, vec![(2, 0), (3, 9), (4, 1), (5, 1)], same);
        assert_eq!(all(&model), [(2, 0), (3, 9), (4, 1), (5, 1)]);
        assert_eq!(kept(&model), Some((3, 9)));
        sync_rows(&model, vec![(0, 0), (1, 0), (2, 0), (3, 9)], same);
        assert_eq!(all(&model), [(0, 0), (1, 0), (2, 0), (3, 9)]);
        // One deleted from the middle, then one put back: the rest kept.
        sync_rows(&model, vec![(0, 0), (1, 0), (3, 9)], same);
        assert_eq!(all(&model), [(0, 0), (1, 0), (3, 9)]);
        sync_rows(&model, vec![(0, 0), (1, 0), (2, 5), (3, 9)], same);
        assert_eq!(all(&model), [(0, 0), (1, 0), (2, 5), (3, 9)]);
        // Several gone at once, and rows in another order.
        sync_rows(&model, vec![(1, 0), (3, 9)], same);
        assert_eq!(all(&model), [(1, 0), (3, 9)]);
        sync_rows(&model, vec![(3, 9), (1, 0)], same);
        assert_eq!(all(&model), [(3, 9), (1, 0)]);
        // Something else entirely, then nothing.
        sync_rows(&model, vec![(7, 0), (1, 0)], same);
        assert_eq!(all(&model), [(7, 0), (1, 0)]);
        sync_rows(&model, Vec::new(), same);
        assert!(all(&model).is_empty());
    }
}

/// A name cut to 32 characters, for places that grow with it (menus, the
/// reply bar): a very long display name made them as wide as the window.
pub fn short_name(name: &str) -> String {
    const MAX: usize = 32;
    if name.chars().count() <= MAX {
        return name.to_owned();
    }
    let cut: String = name.chars().take(MAX - 1).collect();
    format!("{}…", cut.trim_end())
}
