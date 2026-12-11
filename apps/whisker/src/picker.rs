//! Choosing files on Android, inside Whisker: a list of the phone's folders
//! and files, which works where Android's own picker doesn't (Motorola's
//! Secure Folder, say). "From an app…" asks another app instead (Files, a
//! gallery, or a vault such as Enclave), through [`crate::droid`].
//!
//! With the usual access Android shows only photos, videos and music here;
//! other files (key files, documents) need "all files" access, which the
//! list offers to turn on.

use crate::{AppWindow, PickEntry};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel, Weak};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// Thumbnails' size, in pixels.
const THUMB_PX: i32 = 256;
/// Thumbnails made for one folder at most (newest files first).
const MAX_THUMBS: usize = 400;
/// Thumbnails kept, by file; `None`: it has none.
static THUMBS: Mutex<Option<HashMap<PathBuf, Option<SharedPixelBuffer<Rgba8Pixel>>>>> = Mutex::new(None);
/// Bumped each time the list is shown again, so older thumbnail work stops.
static SHOWN: AtomicU64 = AtomicU64::new(0);

/// 1 picture, 2 video, 3 sound, 0 anything else (by extension).
fn kind_of(path: &Path) -> i32 {
    let ext = path.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "heic" | "heif" | "avif" | "bmp" | "tif" | "tiff" | "dng" => 1,
        "mp4" | "m4v" | "mov" | "mkv" | "webm" | "3gp" | "avi" | "ts" => 2,
        "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wav" | "amr" => 3,
        _ => 0,
    }
}

/// A thumbnail of `path`: Android's own (photos, HEIC, videos), or for
/// pictures on older Androids, decoded here.
fn make_thumb(path: &Path, kind: i32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    if let Some((w, h, rgba)) = crate::droid::thumbnail(path, kind == 2, THUMB_PX) {
        return Some(SharedPixelBuffer::clone_from_slice(&rgba, w, h));
    }
    if kind != 1 || std::fs::metadata(path).ok()?.len() > 40 << 20 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    crate::decode(&bytes, THUMB_PX as u32, THUMB_PX as u32, false)
}

/// Makes the thumbnails of what's listed, one at a time in the
/// background, and puts each in its row as it's ready.
fn fill_thumbs(ui: Weak<AppWindow>, files: Vec<(usize, PathBuf, i32)>) {
    let round = SHOWN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        for (row, path, kind) in files.into_iter().take(MAX_THUMBS) {
            if SHOWN.load(Ordering::SeqCst) != round {
                return;
            }
            let cached = THUMBS.lock().unwrap().get_or_insert_with(HashMap::new).get(&path).cloned();
            let thumb = match cached {
                Some(t) => t,
                None => {
                    let t = make_thumb(&path, kind);
                    let mut all = THUMBS.lock().unwrap();
                    let all = all.get_or_insert_with(HashMap::new);
                    if all.len() > 1500 {
                        all.clear();
                    }
                    all.insert(path.clone(), t.clone());
                    t
                }
            };
            let Some(thumb) = thumb else { continue };
            let _ = ui.upgrade_in_event_loop(move |u| {
                if SHOWN.load(Ordering::SeqCst) != round {
                    return;
                }
                let model = u.get_picker_entries();
                if let Some(mut e) = model.row_data(row) {
                    e.thumb = Image::from_rgba8(thumb);
                    model.set_row_data(row, e);
                }
            });
        }
    });
}

/// The phone's shared storage (where Android says it is).
fn root() -> PathBuf {
    crate::droid::storage_root()
}
/// Places offered at the top: (label, folder under [`root`]).
const PLACES: [(&str, &str); 8] = [
    ("Download", "Download"),
    ("Camera", "DCIM/Camera"),
    ("Pictures", "Pictures"),
    ("Movies", "Movies"),
    ("Music", "Music"),
    ("Documents", "Documents"),
    ("Saved by Whisker", "Download/Whisker"),
    ("Phone storage", ""),
];

struct State {
    dir: PathBuf,
    multi: bool,
    /// Extensions shown (lower case); empty: everything.
    exts: Vec<String>,
    picked: Vec<PathBuf>,
    /// What's listed: (path, is a folder).
    entries: Vec<(PathBuf, bool)>,
    done: Option<tokio::sync::oneshot::Sender<Vec<PathBuf>>>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// The apps "From an app…" listed, in order.
static SOURCES: Mutex<Vec<crate::droid::Target>> = Mutex::new(Vec::new());
static UI: OnceLock<Weak<AppWindow>> = OnceLock::new();

/// Wires the list's buttons.
/// Grid or list, as last picked (kept in the settings).
static CHOICE: Mutex<Option<bool>> = Mutex::new(None);

/// The grid-or-list choice kept from before.
pub fn set_choice(grid: Option<bool>) {
    *CHOICE.lock().unwrap() = grid;
}

pub fn install(ui: &AppWindow) {
    let _ = UI.set(ui.as_weak());
    let places: Vec<slint::SharedString> = PLACES.iter().map(|(l, _)| (*l).into()).collect();
    ui.set_picker_places(ModelRc::new(VecModel::from(places)));
    let w = ui.as_weak();
    ui.on_picker_tap(move |i| {
        if let Some(u) = w.upgrade() {
            tap(&u, i as usize);
        }
    });
    let w = ui.as_weak();
    ui.on_picker_place(move |i| {
        let Some((_, sub)) = PLACES.get(i as usize) else { return };
        if let Some(st) = STATE.lock().unwrap().as_mut() {
            st.dir = root().join(sub);
        }
        if let Some(u) = w.upgrade() {
            show(&u, true);
        }
    });
    let w = ui.as_weak();
    ui.on_picker_refresh(move || {
        if let Some(u) = w.upgrade() {
            show(&u, false);
        }
    });
    let w = ui.as_weak();
    ui.on_picker_finish(move |ok| {
        let picked = STATE.lock().unwrap().take().map(|mut st| {
            let picked = if ok { std::mem::take(&mut st.picked) } else { Vec::new() };
            if let Some(tx) = st.done.take() {
                let _ = tx.send(picked);
            }
        });
        let _ = picked;
        if let Some(u) = w.upgrade() {
            u.set_picker_open(false);
        }
    });
    ui.on_picker_all_files(crate::droid::ask_all_files);
    // Another app picks instead: Whisker's own list of them first (not
    // Android's chooser, which opens its Files app when that's the only one,
    // and in a Secure Folder that shows only Recent). The chosen app opens
    // over Whisker; its answer is this list's. What comes back is only ever
    // in memory (see droid).
    let w = ui.as_weak();
    ui.on_picker_apps(move || {
        let w = w.clone();
        std::thread::spawn(move || {
            let sources = crate::droid::pick_sources();
            let icons: Vec<Option<Vec<u8>>> = sources.iter().map(|t| crate::droid::app_icon(&t.id, crate::file_apps::ICON_PX)).collect();
            *SOURCES.lock().unwrap() = sources.clone();
            let _ = w.upgrade_in_event_loop(move |u| {
                let rows: Vec<crate::AppChoice> = sources
                    .into_iter()
                    .zip(icons)
                    .map(|(t, px)| crate::AppChoice { id: t.id.into(), name: t.name.into(), on: false, icon: crate::file_apps::picture(px) })
                    .collect();
                let g = u.global::<crate::FileApps>();
                g.set_sources(ModelRc::new(VecModel::from(rows)));
                g.set_sourcing(true);
            });
        });
    });
    let w = ui.as_weak();
    ui.global::<crate::FileApps>().on_source(move |i| {
        let Some(target) = SOURCES.lock().unwrap().get(i as usize).map(|t| t.id.clone()) else { return };
        let Some(mut st) = STATE.lock().unwrap().take() else { return };
        let Some(tx) = st.done.take() else { return };
        if let Some(u) = w.upgrade() {
            u.global::<crate::FileApps>().set_sourcing(false);
            u.set_picker_open(false);
        }
        let title = w.upgrade().map(|u| u.get_picker_title().to_string()).unwrap_or_default();
        let mimes = mimes_for(&st.exts);
        let multi = st.multi;
        std::thread::spawn(move || {
            let kinds: Vec<&str> = mimes.iter().map(String::as_str).collect();
            let _ = tx.send(crate::droid::pick_from_apps(&title, multi, &kinds, &target));
        });
    });
}

/// The types to ask other apps for, for these extensions: pictures when
/// they're all pictures, else anything (the extensions are checked anyway
/// where the file is used).
fn mimes_for(exts: &[String]) -> Vec<String> {
    if !exts.is_empty() && exts.iter().all(|e| kind_of(Path::new(&format!("a.{e}"))) == 1) { vec!["image/*".into()] } else { Vec::new() }
}

/// Lets the user choose files (one, or with `multi` several) with these
/// extensions (any, when empty). Empty when they cancel.
pub async fn pick(title: &str, exts: &[&str], multi: bool) -> Vec<PathBuf> {
    crate::droid::request_media_access();
    let Some(ui) = UI.get().cloned() else { return Vec::new() };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let start = root().join("Download");
    // One open at a time: a list still open is cancelled.
    if let Some(mut old) = STATE.lock().unwrap().replace(State {
        dir: if start.is_dir() { start } else { root() },
        multi,
        exts: exts.iter().map(|e| e.to_lowercase()).collect(),
        picked: Vec::new(),
        entries: Vec::new(),
        done: Some(tx),
    }) && let Some(tx) = old.done.take()
    {
        let _ = tx.send(Vec::new());
    }
    let title = title.to_owned();
    let _ = ui.upgrade_in_event_loop(move |u| {
        u.set_picker_title(title.into());
        u.set_picker_multi(multi);
        show(&u, true);
        u.set_picker_open(true);
    });
    rx.await.unwrap_or_default()
}

fn tap(u: &AppWindow, i: usize) {
    let finish = {
        let mut guard = STATE.lock().unwrap();
        let Some(st) = guard.as_mut() else { return };
        let Some((path, dir)) = st.entries.get(i).cloned() else { return };
        if dir {
            st.dir = path;
            false
        } else if st.multi {
            match st.picked.iter().position(|p| p == &path) {
                Some(at) => {
                    st.picked.remove(at);
                }
                None => st.picked.push(path),
            }
            false
        } else {
            st.picked = vec![path];
            true
        }
    };
    if finish {
        u.invoke_picker_finish(true);
    } else {
        show(u, true);
    }
}

/// Lists the folder. Without `always`, only when what's in it changed
/// (it's looked at again every moment, for when access is granted).
fn show(u: &AppWindow, always: bool) {
    let mut guard = STATE.lock().unwrap();
    let Some(st) = guard.as_mut() else { return };
    let entries = list(&st.dir, &st.exts);
    if !always && entries.iter().map(|(p, d, _)| (p, d)).eq(st.entries.iter().map(|(p, d)| (p, d))) {
        return;
    }
    let mut rows: Vec<PickEntry> = Vec::new();
    let mut kept: Vec<(PathBuf, bool)> = Vec::new();
    let top = root();
    if st.dir != top
        && let Some(up) = st.dir.parent()
    {
        rows.push(PickEntry { name: "Up a folder".into(), info: "".into(), dir: true, picked: false, up: true, ..Default::default() });
        kept.push((up.to_owned(), true));
    }
    let mut thumbs = Vec::new();
    let mut media = 0;
    let mut files = 0;
    for (path, dir, info) in entries {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let kind = if dir { 0 } else { kind_of(&path) };
        if !dir {
            files += 1;
            if kind == 1 || kind == 2 {
                media += 1;
                thumbs.push((rows.len(), path.clone(), kind));
            }
        }
        // Shown straight away when it was made before.
        let thumb = THUMBS.lock().unwrap().as_ref().and_then(|t| t.get(&path).cloned().flatten()).map(Image::from_rgba8).unwrap_or_default();
        rows.push(PickEntry { name: name.into(), info: info.into(), dir, picked: st.picked.contains(&path), kind, thumb, up: false });
        kept.push((path, dir));
    }
    // As last picked; else, mostly photos and videos: a grid of pictures,
    // like a gallery.
    let grid = CHOICE.lock().unwrap().unwrap_or(files > 0 && media * 2 >= files);
    st.entries = kept;
    let shown = st.dir.strip_prefix(&top).map(|p| format!("Phone storage/{}", p.display())).unwrap_or_else(|_| st.dir.display().to_string());
    u.set_picker_dir(shown.trim_end_matches('/').into());
    u.set_picker_count(st.picked.len() as i32);
    u.set_picker_entries(ModelRc::new(VecModel::from(rows)));
    if always {
        u.set_picker_grid(grid);
    }
    fill_thumbs(u.as_weak(), thumbs);
    u.set_picker_access(if crate::droid::has_all_files() { 2 } else if crate::droid::has_media_access() { 1 } else { 0 });
}

/// A folder's subfolders (by name) then files (newest first), skipping
/// hidden ones: (path, is a folder, size and date).
fn list(dir: &Path, exts: &[String]) -> Vec<(PathBuf, bool, String)> {
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for e in read.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            dirs.push((name.to_lowercase(), e.path()));
        } else {
            let ext = Path::new(&name).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
            if !exts.is_empty() && !exts.contains(&ext) {
                continue;
            }
            let modified = meta.modified().ok();
            files.push((modified, e.path(), meta.len()));
        }
    }
    dirs.sort();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<(PathBuf, bool, String)> = dirs.into_iter().map(|(_, p)| (p, true, String::new())).collect();
    out.extend(files.into_iter().map(|(m, p, len)| {
        let when = m.map(|t| {
            let t = chrono::DateTime::<chrono::Utc>::from(t);
            if crate::UTC_TIMES.load(std::sync::atomic::Ordering::Relaxed) { t.format("%-d %b %Y %H:%M UTC").to_string() } else { t.with_timezone(&chrono::Local).format("%-d %b %Y %H:%M").to_string() }
        }).unwrap_or_default();
        (p, false, format!("{}  ·  {when}", size(len)))
    }));
    out
}

fn size(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / f64::from(1u32 << 30)),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / f64::from(1u32 << 20)),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => format!("{n} bytes"),
    }
}
